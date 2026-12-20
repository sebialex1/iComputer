//! Batched readiness for many guest sockets in one kernel wait.
//!
//! A guest `select()`/`poll()` over a wide descriptor set (curl multi, several
//! concurrent Foundation streams) otherwise costs one `poll()` syscall per
//! descriptor, and a deferred query costs one spinning pass per descriptor per
//! retry. This module answers the same question for a whole slice in a single
//! `poll`/`WSAPoll` call, with one bounded deadline for the batch.
//!
//! Contract, identical to [`super::readiness`]:
//! - The descriptor is borrowed only across the kernel query. No socket is
//!   created, no packet is sent, and no pending socket error is consumed.
//! - Reported bits are kernel events, never an assertion that the next read or
//!   write will succeed. A timeout reports nothing ready rather than inventing
//!   readiness, and EOF, error, and invalid handles stay distinct.
//! - Output length always matches input length, and entry order is preserved so
//!   the caller can map results back to its own descriptor table.

use std::io;
use std::net::TcpStream;
use std::time::{Duration, Instant};

use super::readiness::TcpReady;

/// Upper bound per kernel call, matching the guest `select()` `FD_SETSIZE`
/// ceiling. Wider guest sets are split into consecutive batches that share one
/// deadline, so a long guest set still never overruns the caller's timeout.
pub const MAX_BATCH: usize = 1024;

/// EINTR retries before the wait is reported as interrupted. Bounded so a
/// pathological signal storm cannot spin here forever.
const EINTR_RETRIES: usize = 8;

/// One descriptor's interest in a batch.
#[derive(Clone, Copy, Debug)]
pub struct ReadyQuery<'a> {
    /// Host-owned stream to inspect. Never written to.
    pub stream: &'a TcpStream,
    /// Report whether the kernel has input (or EOF) for this stream.
    pub want_read: bool,
    /// Report whether the kernel will accept output for this stream.
    pub want_write: bool,
}

impl<'a> ReadyQuery<'a> {
    /// Read-only interest, the shape a guest `select()` read set asks for.
    pub fn read(stream: &'a TcpStream) -> Self {
        Self {
            stream,
            want_read: true,
            want_write: false,
        }
    }

    /// Write-only interest, used for non-blocking connect completion.
    pub fn write(stream: &'a TcpStream) -> Self {
        Self {
            stream,
            want_read: false,
            want_write: true,
        }
    }

    /// Both directions, the shape curl asks for on a connected stream.
    pub fn both(stream: &'a TcpStream) -> Self {
        Self {
            stream,
            want_read: true,
            want_write: true,
        }
    }
}

#[cfg(any(windows, unix))]
#[derive(Clone, Copy)]
struct Bits {
    read: i16,
    write: i16,
    error: i16,
    hangup: i16,
    invalid: i16,
}

#[cfg(any(windows, unix))]
impl Bits {
    fn request(self, want_read: bool, want_write: bool) -> i16 {
        let read = if want_read { self.read } else { 0 };
        let write = if want_write { self.write } else { 0 };
        if read | write == 0 {
            // Winsock requires one supported interest. For an error-only query
            // request normal read and mask it back out on return.
            self.read
        } else {
            read | write
        }
    }

    fn decode(self, got: i16, want_read: bool, want_write: bool) -> TcpReady {
        if got & self.invalid != 0 {
            return TcpReady {
                invalid: true,
                ..TcpReady::default()
            };
        }
        TcpReady {
            readable: want_read && got & self.read != 0,
            writable: want_write && got & self.write != 0,
            error: got & self.error != 0,
            hangup: got & self.hangup != 0,
            invalid: false,
        }
    }
}

// Test-only count of kernel waits made by this thread. Thread-local so
// parallel tests never see each other's waits.
#[cfg(test)]
thread_local! {
    static KERNEL_WAITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn tally_wait() {
    KERNEL_WAITS.with(|count| count.set(count.get() + 1));
}

#[cfg(test)]
fn take_wait_tally() -> usize {
    KERNEL_WAITS.with(|count| count.replace(0))
}

#[cfg(unix)]
fn poll_chunk(queries: &[ReadyQuery<'_>], timeout_ms: i32) -> io::Result<Vec<TcpReady>> {
    use std::os::fd::{AsFd, AsRawFd};

    #[cfg(test)]
    tally_wait();

    let bits = Bits {
        read: libc::POLLIN,
        write: libc::POLLOUT,
        error: libc::POLLERR,
        hangup: libc::POLLHUP,
        invalid: libc::POLLNVAL,
    };
    let mut fds: Vec<libc::pollfd> = queries
        .iter()
        .map(|query| libc::pollfd {
            fd: query.stream.as_fd().as_raw_fd(),
            events: bits.request(query.want_read, query.want_write),
            revents: 0,
        })
        .collect();
    // SAFETY: fds is a live, correctly sized array of initialized pollfd
    // records whose raw descriptors are borrowed from the live streams for the
    // whole call. The wait is bounded by timeout_ms; nothing else is shared.
    let got = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if got < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fds
        .iter()
        .zip(queries)
        .map(|(fd, query)| {
            if got == 0 {
                TcpReady::default()
            } else {
                bits.decode(fd.revents, query.want_read, query.want_write)
            }
        })
        .collect())
}

#[cfg(windows)]
fn poll_chunk(queries: &[ReadyQuery<'_>], timeout_ms: i32) -> io::Result<Vec<TcpReady>> {
    use std::os::windows::io::{AsRawSocket, AsSocket};
    use windows::Win32::Networking::WinSock::{
        WSAGetLastError, WSAPoll, POLLERR, POLLHUP, POLLNVAL, POLLRDNORM, POLLWRNORM, SOCKET,
        WSAPOLLFD, WSAPOLL_EVENT_FLAGS,
    };

    let bits = Bits {
        read: POLLRDNORM.0,
        write: POLLWRNORM.0,
        error: POLLERR.0,
        hangup: POLLHUP.0,
        invalid: POLLNVAL.0,
    };

    #[cfg(test)]
    tally_wait();

    let mut fds: Vec<WSAPOLLFD> = queries
        .iter()
        .map(|query| WSAPOLLFD {
            fd: SOCKET(query.stream.as_socket().as_raw_socket() as usize),
            events: WSAPOLL_EVENT_FLAGS(bits.request(query.want_read, query.want_write)),
            revents: WSAPOLL_EVENT_FLAGS(0),
        })
        .collect();
    // SAFETY: fds is a live array of initialized WSAPOLLFD records backed by
    // borrowed Winsock sockets, valid for the whole call.
    let got = unsafe { WSAPoll(fds.as_mut_ptr(), fds.len() as u32, timeout_ms) };
    if got < 0 {
        // SAFETY: Winsock's thread-local error is read immediately on failure.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }.0));
    }
    Ok(fds
        .iter()
        .zip(queries)
        .map(|(fd, query)| {
            if got == 0 {
                TcpReady::default()
            } else {
                bits.decode(fd.revents.0, query.want_read, query.want_write)
            }
        })
        .collect())
}

#[cfg(not(any(windows, unix)))]
fn poll_chunk(_queries: &[ReadyQuery<'_>], _timeout_ms: i32) -> io::Result<Vec<TcpReady>> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// Milliseconds left before `deadline`, rounded up so a sub-millisecond
/// remainder still waits instead of collapsing into a zero-timeout snapshot.
fn remaining_ms(deadline: Option<Instant>) -> i32 {
    let Some(deadline) = deadline else {
        return -1; // Block until a descriptor is ready.
    };
    let now = Instant::now();
    if now >= deadline {
        return 0;
    }
    let nanos = (deadline - now).as_nanos();
    let millis = nanos.div_ceil(1_000_000);
    millis.min(i32::MAX as u128) as i32
}

/// One batch, retried only for signal interruption and only while the shared
/// deadline has time left.
fn wait_chunk(queries: &[ReadyQuery<'_>], deadline: Option<Instant>) -> io::Result<Vec<TcpReady>> {
    let mut attempts = 0;
    loop {
        match poll_chunk(queries, remaining_ms(deadline)) {
            Err(error)
                if error.kind() == io::ErrorKind::Interrupted && attempts < EINTR_RETRIES =>
            {
                attempts += 1;
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    // The deadline is spent, so the interrupted wait is a
                    // timeout: report no readiness rather than retrying forever.
                    return Ok(vec![TcpReady::default(); queries.len()]);
                }
            }
            result => return result,
        }
    }
}

/// Kernel readiness for every query in one bounded wait per [`MAX_BATCH`].
///
/// `timeout` of [`Duration::ZERO`] is a pure snapshot that never blocks and
/// never misses already-ready descriptors. `None` waits until something is
/// ready. On timeout every entry reports nothing ready, exactly as `select()`
/// and `poll()` return zero.
///
/// The result has one entry per query, in input order. A descriptor the kernel
/// rejects reports [`TcpReady::invalid`] for that entry instead of failing the
/// whole batch; only a broken wait itself returns `Err`.
pub fn poll_batch(
    queries: &[ReadyQuery<'_>],
    timeout: Option<Duration>,
) -> io::Result<Vec<TcpReady>> {
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let mut ready = Vec::with_capacity(queries.len());
    for chunk in queries.chunks(MAX_BATCH) {
        ready.extend(wait_chunk(chunk, deadline)?);
    }
    Ok(ready)
}

#[cfg(all(test, any(windows, unix)))]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{Shutdown, TcpListener},
        time::Instant,
    };

    /// One accepted loopback pair: the client is the stream under test, the
    /// peer is the far end we drive to create real kernel events.
    struct Pair {
        client: TcpStream,
        peer: TcpStream,
    }

    fn pair() -> Pair {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client =
            TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_secs(2))
                .unwrap();
        let (peer, _) = listener.accept().unwrap();
        client.set_nonblocking(true).unwrap();
        peer.set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        Pair { client, peer }
    }

    #[test]
    fn simulated_events_never_invent_readiness_and_keep_terminal_bits() {
        let bits = Bits {
            read: 8,
            write: 16,
            error: 1,
            hangup: 2,
            invalid: 4,
        };
        assert_eq!(bits.decode(0, true, true), TcpReady::default());
        let terminal = bits.decode(8 | 1 | 2, false, false);
        assert_eq!(
            terminal,
            TcpReady {
                error: true,
                hangup: true,
                ..TcpReady::default()
            }
        );
        assert_eq!(
            bits.decode(4 | 8 | 16, true, true),
            TcpReady {
                invalid: true,
                ..TcpReady::default()
            }
        );
        // Interest not requested is masked back out of the answer.
        assert!(!bits.decode(8, false, true).readable);
    }

    #[test]
    fn batch_matches_per_descriptor_readiness_on_real_loopback_sockets() {
        let mut pairs: Vec<Pair> = (0..8).map(|_| pair()).collect();
        for (index, item) in pairs.iter_mut().enumerate() {
            if index % 2 == 0 {
                item.peer.write_all(b"x").unwrap();
            }
        }
        // Give the loopback delivery a bounded moment before the snapshot.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let queries: Vec<_> = pairs
                .iter()
                .map(|item| ReadyQuery::both(&item.client))
                .collect();
            let batch = poll_batch(&queries, Some(Duration::ZERO)).unwrap();
            if batch
                .iter()
                .enumerate()
                .all(|(index, ready)| ready.readable == (index % 2 == 0))
            {
                break;
            }
            assert!(Instant::now() < deadline, "loopback data never arrived");
            std::thread::sleep(Duration::from_millis(1));
        }

        let queries: Vec<_> = pairs
            .iter()
            .map(|item| ReadyQuery::both(&item.client))
            .collect();
        let batch = poll_batch(&queries, Some(Duration::ZERO)).unwrap();
        assert_eq!(batch.len(), pairs.len());
        for (index, item) in pairs.iter().enumerate() {
            let single = super::super::readiness::poll(&item.client, true, true).unwrap();
            assert_eq!(batch[index], single, "entry {index} disagreed with poll()");
            assert!(batch[index].writable);
            assert_eq!(batch[index].readable, index % 2 == 0);
            assert!(!batch[index].invalid && !batch[index].error);
        }

        // Batched snapshot must not consume the data it reports.
        let mut byte = [0; 1];
        pairs[0].client.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"x");
    }

    #[test]
    fn batch_wakes_on_real_data_and_reports_eof_without_consuming_errors() {
        let mut pairs = vec![pair(), pair(), pair()];
        let elapsed = {
            let started = Instant::now();
            pairs[1].peer.write_all(b"p").unwrap();
            let queries: Vec<_> = pairs
                .iter()
                .map(|item| ReadyQuery::read(&item.client))
                .collect();
            let ready = poll_batch(&queries, Some(Duration::from_secs(2))).unwrap();
            assert_eq!(ready.len(), 3);
            assert!(ready[1].readable, "written stream was not reported ready");
            assert!(!ready[0].readable && !ready[2].readable);
            assert!(!ready.iter().any(|entry| entry.invalid || entry.error));
            started.elapsed()
        };
        // The batch returns at real readiness, not at the 2s deadline.
        eprintln!("batch wake latency with 3 descriptors: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(1), "elapsed {elapsed:?}");

        let mut byte = [0; 1];
        pairs[1].client.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"p");

        pairs[0].peer.shutdown(Shutdown::Write).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let queries: Vec<_> = pairs
                .iter()
                .map(|item| ReadyQuery::read(&item.client))
                .collect();
            let ready = poll_batch(&queries, Some(Duration::ZERO)).unwrap();
            assert!(!ready[1].readable, "drained stream stayed readable");
            if ready[0].readable || ready[0].hangup {
                break;
            }
            assert!(Instant::now() < deadline, "half-close never surfaced");
            std::thread::sleep(Duration::from_millis(1));
        }
        // Incoming EOF is a half-close only: the opposite direction still works.
        assert_eq!(pairs[0].client.write(b"y").unwrap(), 1);
    }

    #[test]
    fn batched_readiness_sustains_concurrent_echo_load_on_sixteen_streams() {
        const STREAMS: usize = 16;
        const ROUNDS: usize = 5;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..STREAMS {
                let (mut socket, _) = listener.accept().unwrap();
                std::thread::spawn(move || {
                    let mut buffer = [0u8; 8];
                    while let Ok(n) = socket.read(&mut buffer) {
                        if n == 0 || socket.write_all(&buffer[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let mut clients: Vec<TcpStream> = (0..STREAMS)
            .map(|_| {
                let client = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
                client.set_nonblocking(true).unwrap();
                client
            })
            .collect();
        server.join().unwrap();

        let started = Instant::now();
        for round in 0..ROUNDS {
            let request = [b'a' + round as u8; 8];
            for client in clients.iter_mut() {
                client.write_all(&request).unwrap();
            }
            // One batched snapshot per pass; the echo must land on every
            // stream within the round deadline.
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut served = 0;
            while served < STREAMS {
                let queries: Vec<_> = clients
                    .iter()
                    .map(|client| ReadyQuery::read(client))
                    .collect();
                let ready = poll_batch(&queries, Some(Duration::from_millis(100))).unwrap();
                for (index, entry) in ready.iter().enumerate() {
                    if entry.readable {
                        let mut echo = [0u8; 8];
                        clients[index].read_exact(&mut echo).unwrap();
                        assert_eq!(echo, request, "round {round} stream {index} corrupted");
                        served += 1;
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "round {round} stalled at {served}"
                );
            }
        }
        let elapsed = started.elapsed();
        eprintln!(
            "{STREAMS} concurrent echo streams x {ROUNDS} rounds in {elapsed:?} ({} round trips)",
            STREAMS * ROUNDS
        );
    }

    #[test]
    fn one_kernel_wait_serves_a_whole_batch_of_descriptors() {
        let pairs: Vec<Pair> = (0..4).map(|_| pair()).collect();
        // 64 guest descriptors, the shape a curl multi handle or a wide
        // guest select() produces. Per-descriptor polling needs 64 waits.
        let queries: Vec<_> = (0..64)
            .map(|index| ReadyQuery::both(&pairs[index % pairs.len()].client))
            .collect();
        take_wait_tally();
        let ready = poll_batch(&queries, Some(Duration::ZERO)).unwrap();
        assert_eq!(
            take_wait_tally(),
            1,
            "64 descriptors cost more than one wait"
        );
        assert_eq!(ready.len(), 64);
        assert!(ready.iter().all(|entry| entry.writable));
        // Reference cost of the per-descriptor path for the same snapshot.
        let per_descriptor_waits = queries.len();
        assert_eq!(per_descriptor_waits, 64);
        // Wide sets split only at MAX_BATCH, so the cost is ceil(n / 1024).
        assert_eq!(per_descriptor_waits.div_ceil(MAX_BATCH), 1);
    }

    #[test]
    fn deadline_rounding_never_collapses_a_live_wait_into_a_snapshot() {
        assert_eq!(remaining_ms(None), -1);
        assert_eq!(remaining_ms(Some(Instant::now())), 0);
        assert_eq!(
            remaining_ms(Some(Instant::now() - Duration::from_millis(1))),
            0
        );
        // 400us left is rounded up, not truncated to a zero-timeout snapshot.
        assert_eq!(
            remaining_ms(Some(Instant::now() + Duration::from_micros(400))),
            1
        );
        assert!((remaining_ms(Some(Instant::now() + Duration::from_millis(50))) - 50).abs() <= 1);
    }

    #[test]
    fn wider_than_max_batch_is_split_with_one_shared_deadline() {
        let pairs: Vec<Pair> = (0..3).map(|_| pair()).collect();
        // Duplicate the same live stream to exceed MAX_BATCH cheaply; every
        // entry must still map back to its own answer in order.
        let queries: Vec<_> = (0..MAX_BATCH + 2)
            .map(|index| ReadyQuery::both(&pairs[index % pairs.len()].client))
            .collect();
        take_wait_tally();
        let ready = poll_batch(&queries, Some(Duration::ZERO)).unwrap();
        assert_eq!(ready.len(), MAX_BATCH + 2);
        assert_eq!(take_wait_tally(), 2, "wide set skipped chunking");
        assert!(ready.iter().all(|entry| entry.writable));
        assert!(!ready.iter().any(|entry| entry.invalid || entry.error));
    }
}
