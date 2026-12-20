//! Bounded reading of an HTTP response body, with an honest outcome.
//!
//! A guest request must never be allowed to make the host buffer an unbounded
//! response, and it must never be handed a body that is silently short. Those
//! two requirements pull in opposite directions, so this module does both
//! explicitly:
//!
//! - Reading stops at a byte limit ([`MAX_BODY_BYTES`] by default), so peak
//!   memory stays bounded no matter what a server sends.
//! - Reaching the limit is *proven*, not assumed: after the limit is filled the
//!   reader performs one single-byte probe. `Ok(0)` means the body genuinely
//!   ended at the limit and the body is complete; any byte means the server had
//!   more to send and the result is [`BodyOutcome::Truncated`].
//! - A body shorter than its own `Content-Length` is reported as
//!   [`BodyOutcome::Incomplete`], and one longer than it as
//!   [`BodyOutcome::Overrun`] (trimmed to the declared length, which is what
//!   HTTP framing says the body is).
//!
//! Only [`BodyOutcome::Complete`] is [`BoundedBody::deliverable`]. A truncated
//! or short body is a failed transfer, not a successful one with fewer bytes:
//! handing a partial payload to a guest that asked for it would be a silent
//! data corruption, so callers fail the request and the outcome is logged.
//!
//! Bodies with no declared length (chunked transfer coding, or HTTP/1.0 style
//! connection-close framing) pass `declared: None`; for those, reaching EOF
//! within the limit is complete by definition.

use std::io::{self, ErrorKind, Read};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Default ceiling for one response body: 8 MiB, matching the HTTPS transport's
/// existing `MAX_RESPONSE_BODY` so plain HTTP and TLS behave the same way.
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Ceiling for one response head, including the terminating blank line.
/// Matches `https::MAX_RESPONSE_HEADERS_BYTES` so both transports agree.
pub const MAX_HEAD_BYTES: usize = 64 * 1024;

/// Read granularity. Deliberately small: the cap is enforced per read, so a
/// large chunk size would briefly exceed the limit in memory before trimming.
const CHUNK_BYTES: usize = 16 * 1024;

/// One always-on line per abnormal body, capped so a looping guest cannot flood
/// a device log. Complete bodies stay silent; the request log already covers
/// them.
const LOG_LIMIT: usize = 32;

/// How a response body ended, as measured rather than assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyOutcome {
    /// The body ended at or before the limit and, when the server declared a
    /// length, delivered exactly that many bytes.
    Complete,
    /// The server had more bytes than `limit` allowed. `bytes` holds exactly
    /// `limit` bytes of the body; the rest was not read.
    Truncated { limit: usize },
    /// The connection ended before the declared `Content-Length` was reached.
    Incomplete { declared: u64 },
    /// The server sent more bytes than it declared. `bytes` holds exactly
    /// `declared` bytes, per HTTP framing.
    Overrun { declared: u64 },
}

impl BodyOutcome {
    pub fn is_complete(self) -> bool {
        matches!(self, Self::Complete)
    }

    /// Short name used in the device log line.
    fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Truncated { .. } => "truncated",
            Self::Incomplete { .. } => "incomplete",
            Self::Overrun { .. } => "overrun",
        }
    }
}

/// A body read under a byte limit, together with what actually happened.
#[derive(Debug, Clone)]
pub struct BoundedBody {
    bytes: Vec<u8>,
    outcome: BodyOutcome,
    declared: Option<u64>,
    limit: usize,
}

impl BoundedBody {
    /// The bytes that may be handed on. For every non-complete outcome these
    /// are a prefix of the wire body, not the whole thing; check
    /// [`Self::outcome`] before using them.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    pub fn outcome(&self) -> BodyOutcome {
        self.outcome
    }

    /// The `Content-Length` the server declared, when it declared one.
    pub fn declared(&self) -> Option<u64> {
        self.declared
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Whether this body may be reported to the guest as a successful response.
    /// Only a complete body may: a truncated or short body must fail the
    /// transfer instead of arriving silently shortened.
    pub fn deliverable(&self) -> bool {
        self.outcome.is_complete()
    }

    /// Human-readable reason for a body that may not be delivered, for the
    /// host's error path. `None` when the body is complete.
    pub fn fault(&self) -> Option<String> {
        match self.outcome {
            BodyOutcome::Complete => None,
            BodyOutcome::Truncated { limit } => Some(format!(
                "response body exceeded host limit of {limit} bytes"
            )),
            BodyOutcome::Incomplete { declared } => Some(format!(
                "response body ended at {} of {declared} declared bytes",
                self.bytes.len()
            )),
            BodyOutcome::Overrun { declared } => Some(format!(
                "response body exceeded its declared {declared} bytes"
            )),
        }
    }
}

/// Read a body from `reader` under `limit` bytes, using `declared` (the
/// server's `Content-Length`, if it sent one) only to verify framing.
///
/// The declared length never raises the ceiling: a server claiming 4 GiB still
/// yields at most `limit` bytes. It never lowers it either, because a short
/// body is a fault to report rather than a reason to read less.
///
/// I/O errors are returned as-is so the caller keeps the error kind, which is
/// what distinguishes a refused or reset connection from a timeout.
pub fn read_bounded(
    reader: &mut impl Read,
    limit: usize,
    declared: Option<u64>,
) -> io::Result<BoundedBody> {
    let mut bytes = Vec::new();
    let mut chunk = vec![0u8; CHUNK_BYTES.min(limit).max(1)];
    let mut over_limit = false;

    loop {
        let room = limit - bytes.len();
        // Once the limit is filled, ask for exactly one byte: that single probe
        // is what turns "we stopped" into "the server had more", and it keeps a
        // body that ends exactly at the limit from being called truncated.
        let want = room.min(chunk.len()).max(1);
        match reader.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(read) => {
                if room == 0 {
                    over_limit = true;
                    break;
                }
                if read > room {
                    // Cannot happen with `want <= room`, but capping here keeps
                    // the limit a real invariant rather than a convention.
                    bytes.extend_from_slice(&chunk[..room]);
                    over_limit = true;
                    break;
                }
                bytes.extend_from_slice(&chunk[..read]);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }

    let received = bytes.len() as u64;
    let outcome = if over_limit {
        BodyOutcome::Truncated { limit }
    } else {
        match declared {
            Some(declared) if received < declared => BodyOutcome::Incomplete { declared },
            Some(declared) if received > declared => {
                // HTTP framing says the body is exactly `declared` bytes; the
                // rest belongs to the next response and is not ours to keep.
                let keep = usize::try_from(declared)
                    .unwrap_or(usize::MAX)
                    .min(bytes.len());
                bytes.truncate(keep);
                BodyOutcome::Overrun { declared }
            }
            _ => BodyOutcome::Complete,
        }
    };

    let body = BoundedBody {
        bytes,
        outcome,
        declared,
        limit,
    };
    if !outcome.is_complete() {
        log_outcome(&body);
    }
    Ok(body)
}

/// One line per abnormal body. Sizes only: never a path, header value or body
/// byte, so a log made for debugging cannot leak guest traffic.
fn log_outcome(body: &BoundedBody) {
    static EMITTED: AtomicUsize = AtomicUsize::new(0);
    if EMITTED.fetch_add(1, Ordering::Relaxed) >= LOG_LIMIT {
        return;
    }
    eprintln!(
        "[wineglass:net-body] outcome={} limit={} received={} declared={}",
        body.outcome.label(),
        body.limit,
        body.bytes.len(),
        match body.declared {
            Some(declared) => declared.to_string(),
            None => "none".to_owned(),
        },
    );
}

/// Reads one HTTP response head, returning it (terminator included) together
/// with any bytes that were read past it, so the caller can hand those to
/// [`read_bounded`] via `Cursor::new(leftover).chain(stream)` and not lose body
/// bytes that arrived in the same segment as the head.
///
/// The head is capped at `max`: a server that never sends a blank line cannot
/// make the host buffer without end. EOF before the terminator is an error, not
/// a short head, because the caller has nothing valid to parse either way.
pub fn read_head(reader: &mut impl Read, max: usize) -> io::Result<(Vec<u8>, Vec<u8>)> {
    const TERMINATOR: &[u8] = b"\r\n\r\n";
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; CHUNK_BYTES];
    let mut scanned = 0usize;
    loop {
        // Only rescan from just before the previous end, so a large head is
        // linear in its size rather than quadratic in the number of reads.
        let from = scanned.saturating_sub(TERMINATOR.len() - 1);
        if let Some(found) = find(&buf[from..], TERMINATOR) {
            let end = from + found + TERMINATOR.len();
            let leftover = buf.split_off(end);
            return Ok((buf, leftover));
        }
        scanned = buf.len();
        if buf.len() >= max {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                format!("HTTP response head exceeded {max} bytes"),
            ));
        }
        let room = max - buf.len();
        let want = room.min(chunk.len());
        match reader.read(&mut chunk[..want]) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "HTTP response ended before its header terminator",
                ))
            }
            Ok(read) => buf.extend_from_slice(&chunk[..read]),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// The `Content-Length` a head declares, or `None` when the body length is not
/// declared or not trustworthy.
///
/// RFC 9112 6.3 gives Transfer-Encoding precedence over Content-Length and says
/// a message with both "ought to be handled as an error"; treating the declared
/// length as unknown in that case is the conservative reading, and it also
/// removes the request-smuggling shape where the two disagree. Duplicate
/// Content-Length values are accepted only when identical, per the RFC 9110
/// errata for a folded field; a conflict leaves the length unknown rather than
/// guessing which one frames the body.
pub fn declared_length(head: &[u8]) -> Option<u64> {
    if is_chunked(head) {
        return None;
    }
    let text = String::from_utf8_lossy(head);
    let mut found: Option<u64> = None;
    for line in text.split("\r\n").skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("content-length") {
            continue;
        }
        for part in value.split(',') {
            let parsed = part.trim().parse::<u64>().ok()?;
            match found {
                Some(seen) if seen != parsed => return None,
                _ => found = Some(parsed),
            }
        }
    }
    found
}

/// Whether the head's final transfer coding is `chunked`, which is the only
/// shape where chunk framing (not a length, not connection close) ends the
/// body. `Transfer-Encoding: gzip, chunked` is chunked; `chunked, gzip` is not,
/// and RFC 9112 6.3 then reads until the server closes.
pub fn is_chunked(head: &[u8]) -> bool {
    let text = String::from_utf8_lossy(head);
    text.split("\r\n").skip(1).any(|line| {
        let Some((name, value)) = line.split_once(':') else {
            return false;
        };
        name.trim().eq_ignore_ascii_case("transfer-encoding")
            && value
                .rsplit(',')
                .next()
                .map(|last| last.trim().eq_ignore_ascii_case("chunked"))
                .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;

    /// A reader that hands out at most `step` bytes per call, like a slow
    /// socket: the limit must hold across many partial reads, not just one.
    struct Trickle {
        data: Cursor<Vec<u8>>,
        step: usize,
    }

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let step = self.step.min(buf.len());
            self.data.read(&mut buf[..step])
        }
    }

    #[test]
    fn complete_body_within_limit_is_complete() {
        let mut reader = Cursor::new(vec![7u8; 100]);
        let body = read_bounded(&mut reader, 1024, Some(100)).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Complete);
        assert_eq!(body.bytes().len(), 100);
        assert!(body.deliverable());
        assert_eq!(body.fault(), None);
    }

    #[test]
    fn body_ending_exactly_at_limit_is_not_called_truncated() {
        // The probe read must report EOF here, not "there might be more".
        let mut reader = Cursor::new(vec![3u8; 1024]);
        let body = read_bounded(&mut reader, 1024, Some(1024)).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Complete);
        assert_eq!(body.bytes().len(), 1024);
        assert!(body.deliverable());
    }

    #[test]
    fn body_over_limit_is_truncated_and_holds_exactly_limit_bytes() {
        let mut reader = Cursor::new((0..5000u32).map(|n| n as u8).collect::<Vec<_>>());
        let body = read_bounded(&mut reader, 1024, None).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Truncated { limit: 1024 });
        assert_eq!(body.bytes().len(), 1024);
        assert_eq!(body.bytes()[1023], (1023u32 as u8));
        assert!(!body.deliverable());
        assert!(body.fault().unwrap().contains("exceeded host limit"));
    }

    #[test]
    fn declared_length_over_limit_still_capped() {
        // A server may claim any length; the ceiling is ours, not its claim.
        let mut reader = Cursor::new(vec![9u8; 4096]);
        let body = read_bounded(&mut reader, 512, Some(4 * 1024 * 1024)).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Truncated { limit: 512 });
        assert_eq!(body.bytes().len(), 512);
    }

    #[test]
    fn trickled_body_over_limit_is_truncated_at_limit() {
        let mut reader = Trickle {
            data: Cursor::new((0..2000u32).map(|n| n as u8).collect()),
            step: 7,
        };
        let body = read_bounded(&mut reader, 300, None).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Truncated { limit: 300 });
        assert_eq!(body.bytes().len(), 300);
        assert_eq!(
            body.bytes(),
            &(0..300u32).map(|n| n as u8).collect::<Vec<_>>()[..]
        );
    }

    #[test]
    fn body_short_of_declared_length_is_incomplete() {
        let mut reader = Cursor::new(vec![1u8; 10]);
        let body = read_bounded(&mut reader, 1024, Some(100)).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Incomplete { declared: 100 });
        assert_eq!(body.bytes().len(), 10);
        assert!(!body.deliverable());
        assert!(body.fault().unwrap().contains("10 of 100"));
    }

    #[test]
    fn body_longer_than_declared_length_is_overrun_and_trimmed() {
        let mut reader = Cursor::new(vec![5u8; 20]);
        let body = read_bounded(&mut reader, 1024, Some(10)).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Overrun { declared: 10 });
        assert_eq!(body.bytes().len(), 10);
        assert!(!body.deliverable());
    }

    #[test]
    fn undeclared_body_ending_at_eof_is_complete() {
        // Chunked and connection-close bodies have no declared length; EOF is
        // the only end marker and it is not a fault.
        let mut reader = Cursor::new(vec![2u8; 10]);
        let body = read_bounded(&mut reader, 1024, None).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Complete);
        assert_eq!(body.bytes().len(), 10);
    }

    #[test]
    fn zero_limit_still_reads_nothing_and_reports_truthfully() {
        let mut empty = Cursor::new(Vec::new());
        let body = read_bounded(&mut empty, 0, Some(0)).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Complete);
        assert!(body.bytes().is_empty());

        let mut nonempty = Cursor::new(vec![1u8; 4]);
        let body = read_bounded(&mut nonempty, 0, None).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Truncated { limit: 0 });
        assert!(body.bytes().is_empty());
    }

    #[test]
    fn io_error_keeps_its_kind() {
        struct Refused;
        impl Read for Refused {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(ErrorKind::ConnectionReset, "reset"))
            }
        }
        let error = read_bounded(&mut Refused, 1024, None).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ConnectionReset);
    }

    #[test]
    fn read_head_splits_at_terminator_and_returns_leftover() {
        let wire = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello".to_vec();
        let mut reader = Cursor::new(wire);
        let (head, leftover) = read_head(&mut reader, MAX_HEAD_BYTES).unwrap();
        assert_eq!(head, b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\n");
        assert_eq!(leftover, b"hello");
        assert_eq!(declared_length(&head), Some(5));
    }

    #[test]
    fn read_head_handles_terminator_split_across_reads() {
        // A terminator arriving a few bytes at a time is the case a naive
        // "did this read end with CRLFCRLF" check gets wrong. Every read width
        // must yield the same head, and the bytes consumed (head plus leftover)
        // must be an exact prefix of the wire: no byte dropped, none invented.
        const WIRE: &[u8] = b"HTTP/1.1 204 No Content\r\n\r\nbody-after";
        const HEAD: &[u8] = b"HTTP/1.1 204 No Content\r\n\r\n";
        for step in [1usize, 2, 3, 5, 7, 8, 13, 64] {
            let mut reader = Trickle {
                data: Cursor::new(WIRE.to_vec()),
                step,
            };
            let (head, leftover) = read_head(&mut reader, MAX_HEAD_BYTES)
                .unwrap_or_else(|error| panic!("step {step} failed: {error}"));
            assert_eq!(head, HEAD, "step {step} split the head wrong");
            let mut consumed = head.clone();
            consumed.extend_from_slice(&leftover);
            assert_eq!(
                consumed.len(),
                HEAD.len() + leftover.len(),
                "step {step} overlapped head and leftover"
            );
            assert!(
                WIRE.starts_with(&consumed),
                "step {step} consumed bytes that are not a wire prefix"
            );
        }
    }

    #[test]
    fn read_head_refuses_head_past_cap() {
        let wire = vec![b'a'; 4096];
        let mut reader = Cursor::new(wire);
        let error = read_head(&mut reader, 1024).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(error.to_string().contains("exceeded 1024 bytes"));
    }

    #[test]
    fn read_head_reports_eof_without_terminator() {
        let mut reader = Cursor::new(b"HTTP/1.1 200 OK\r\nContent-Length: 5".to_vec());
        let error = read_head(&mut reader, MAX_HEAD_BYTES).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
    }

    #[test]
    fn declared_length_reads_content_length_case_insensitively() {
        let head = b"HTTP/1.1 200 OK\r\ncontent-LENGTH: 42\r\n\r\n";
        assert_eq!(declared_length(head), Some(42));
        let absent = b"HTTP/1.1 200 OK\r\nServer: fixture\r\n\r\n";
        assert_eq!(declared_length(absent), None);
    }

    #[test]
    fn declared_length_ignores_length_when_chunked_frames_the_body() {
        // RFC 9112 6.3: Transfer-Encoding wins, so a stray Content-Length must
        // not be used to verify or bound a chunked body.
        let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 99\r\n\r\n";
        assert!(is_chunked(head));
        assert_eq!(declared_length(head), None);
    }

    #[test]
    fn declared_length_accepts_identical_repeats_and_rejects_conflicts() {
        let same = b"HTTP/1.1 200 OK\r\nContent-Length: 42, 42\r\n\r\n";
        assert_eq!(declared_length(same), Some(42));
        let twice = b"HTTP/1.1 200 OK\r\nContent-Length: 42\r\nContent-Length: 42\r\n\r\n";
        assert_eq!(declared_length(twice), Some(42));
        let conflict = b"HTTP/1.1 200 OK\r\nContent-Length: 42\r\nContent-Length: 7\r\n\r\n";
        assert_eq!(declared_length(conflict), None);
        let garbage = b"HTTP/1.1 200 OK\r\nContent-Length: 12abc\r\n\r\n";
        assert_eq!(declared_length(garbage), None);
    }

    #[test]
    fn chunked_detection_requires_chunked_as_final_coding() {
        let final_chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n";
        assert!(is_chunked(final_chunked));
        // Chunked first means the transfer ends at connection close, so the
        // body must be read as an undeclared stream instead.
        let not_final = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, gzip\r\n\r\n";
        assert!(!is_chunked(not_final));
        let absent = b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n";
        assert!(!is_chunked(absent));
    }

    /// End to end over a real TCP socket: a server streams 3 MiB compressed of
    /// a 64 KiB-limited body, and the host must stop at the limit, prove there
    /// was more, and report truncation while the connection is still open.
    #[test]
    fn real_socket_body_over_limit_is_truncated_at_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        const TOTAL: usize = 3 * 1024 * 1024;
        const LIMIT: usize = 64 * 1024;

        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let block = vec![0xa5u8; 32 * 1024];
            let mut sent = 0;
            // The client stops reading at the limit, so a closed peer is
            // expected; count what the kernel accepted and stop on error.
            while sent < TOTAL {
                match socket.write(&block) {
                    Ok(0) => break,
                    Ok(written) => sent += written,
                    Err(_) => break,
                }
            }
            sent
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let body = read_bounded(&mut client, LIMIT, None).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Truncated { limit: LIMIT });
        assert_eq!(body.bytes().len(), LIMIT);
        assert!(body.bytes().iter().all(|&b| b == 0xa5));
        assert!(!body.deliverable());

        drop(client);
        let sent = server.join().unwrap();
        // The truncation proof is the client-side probe above; this confirms the
        // peer really was streaming a body much larger than the host kept.
        assert!(
            sent >= 32 * 1024,
            "server accepted only {sent} bytes, expected an active stream"
        );
        assert!(TOTAL > LIMIT);
    }

    /// End to end over a real TCP socket with a body that fits: the host reads
    /// it whole, the declared length matches, and early EOF is not invented.
    #[test]
    fn real_socket_complete_body_is_delivered_whole() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        const LEN: usize = 200 * 1024;

        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let block = vec![0x5cu8; LEN];
            socket.write_all(&block).unwrap();
            socket.flush().unwrap();
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let body = read_bounded(&mut client, MAX_BODY_BYTES, Some(LEN as u64)).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Complete);
        assert_eq!(body.bytes().len(), LEN);
        assert!(body.deliverable());
        server.join().unwrap();
    }

    /// Bytes the host actually pulls from the peer. This is the memory demand:
    /// a bounded reader must not ask for more than one probing byte past its
    /// limit, no matter how much the server has queued.
    struct Counting {
        remaining: usize,
        consumed: usize,
        value: u8,
    }

    impl Read for Counting {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                return Ok(0);
            }
            let take = buf.len().min(self.remaining);
            for slot in &mut buf[..take] {
                *slot = self.value;
            }
            self.remaining -= take;
            self.consumed += take;
            Ok(take)
        }
    }

    #[test]
    fn consumed_bytes_stay_at_limit_plus_one_probe() {
        const LIMIT: usize = 1024 * 1024;
        let mut reader = Counting {
            remaining: 8 * 1024 * 1024,
            consumed: 0,
            value: 0x11,
        };
        let body = read_bounded(&mut reader, LIMIT, Some(8 * 1024 * 1024)).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Truncated { limit: LIMIT });
        assert_eq!(body.bytes().len(), LIMIT);
        // One probe byte proves more was queued; nothing beyond it is read.
        assert_eq!(
            reader.consumed,
            LIMIT + 1,
            "bounded read pulled {} bytes from the peer for a {LIMIT} byte limit",
            reader.consumed
        );
        assert_eq!(reader.remaining, 8 * 1024 * 1024 - LIMIT - 1);
    }

    fn http_get(addr: std::net::SocketAddr) -> TcpStream {
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        client
            .write_all(b"GET /large HTTP/1.1\r\nHost: fixture\r\nConnection: close\r\n\r\n")
            .unwrap();
        client
    }

    /// End to end against a real HTTP/1.1 server: the head advertises 5 MiB, the
    /// server streams it, and the host must keep 64 KiB and report truncation
    /// rather than buffering the whole response.
    #[test]
    fn real_http_response_over_limit_reports_truncation() {
        const DECLARED: usize = 5 * 1024 * 1024;
        const LIMIT: usize = 64 * 1024;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                match socket.read(&mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => request.push(byte[0]),
                }
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {DECLARED}\r\nConnection: close\r\n\r\n"
            );
            if socket.write_all(head.as_bytes()).is_err() {
                return;
            }
            let block = vec![0x42u8; 32 * 1024];
            let mut sent = 0;
            while sent < DECLARED {
                if socket.write_all(&block).is_err() {
                    break;
                }
                sent += block.len();
            }
        });

        let mut client = http_get(addr);
        // Exactly the composition the transport integration uses: split the
        // head, then bound the body with any bytes that arrived alongside it.
        let (head, leftover) = read_head(&mut client, MAX_HEAD_BYTES).unwrap();
        assert!(head.starts_with(b"HTTP/1.1 200 OK"), "head was {head:?}");
        let declared = declared_length(&head);
        assert_eq!(declared, Some(DECLARED as u64));

        let mut reader = std::io::Cursor::new(leftover).chain(&mut client);
        let body = read_bounded(&mut reader, LIMIT, declared).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Truncated { limit: LIMIT });
        assert_eq!(body.bytes().len(), LIMIT);
        assert_eq!(body.declared(), Some(DECLARED as u64));
        assert!(!body.deliverable());
        // The host must never hand this on as a successful 5 MiB response.
        assert!(body
            .fault()
            .unwrap()
            .contains("exceeded host limit of 65536 bytes"));
        drop(client);
        server.join().unwrap();
    }

    /// End to end against a real HTTP/1.1 server that lies about its length:
    /// 5 KiB declared, 100 bytes sent, then the connection closes. RFC 9112
    /// 6.3 says such a message is incomplete and the recipient must treat it as
    /// such, so the body must not be delivered as a success.
    #[test]
    fn real_http_response_short_of_content_length_is_incomplete() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                match socket.read(&mut byte) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => request.push(byte[0]),
                }
            }
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5000\r\nConnection: close\r\n\r\n")
                .unwrap();
            socket.write_all(&vec![0x7eu8; 100]).unwrap();
            socket.flush().unwrap();
            // Dropping closes the connection before the declared 5000 bytes.
        });

        let mut client = http_get(addr);
        let (head, leftover) = read_head(&mut client, MAX_HEAD_BYTES).unwrap();
        let declared = declared_length(&head);
        assert_eq!(declared, Some(5000));
        let mut reader = std::io::Cursor::new(leftover).chain(&mut client);
        let body = read_bounded(&mut reader, MAX_BODY_BYTES, declared).unwrap();
        assert_eq!(body.outcome(), BodyOutcome::Incomplete { declared: 5000 });
        assert_eq!(body.bytes().len(), 100);
        assert!(!body.deliverable());
        assert!(body.fault().unwrap().contains("100 of 5000"));
        server.join().unwrap();
    }
}
