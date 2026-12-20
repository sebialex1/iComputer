//! Non-blocking connect completion observed through `poll(POLLOUT)`.
//!
//! A Darwin guest dials with `connect(2)` on an `O_NONBLOCK` socket and gets
//! `EINPROGRESS`. The handshake then finishes asynchronously, and the guest
//! learns about it the way the kernel reports it: a finished handshake makes
//! the descriptor writable, so a `poll(POLLOUT)` (or the write set of
//! `select(2)`) wakes up, and `getsockopt(SO_ERROR)` carries the result exactly
//! once.
//!
//! A failed dial is a completion too, but the platforms disagree on the bits.
//! Linux reports writable plus hangup for a refused connect; Darwin reports
//! hangup with the error in `SO_ERROR` and no writability, because a socket
//! that will never connect is not writable. Both are completion, so `POLLERR`
//! and `POLLHUP` count as "the kernel finished" here and the answer is then
//! resolved through `SO_ERROR`; the raw bits are never forwarded to the guest,
//! and success is never inferred from a readiness bit alone.
//!
//! This module keeps no table, no descriptor namespace and no thread. It owns
//! one in-progress dial and answers one zero-wait question at a time, which is
//! what the host readiness path needs. It deliberately depends only on `std`
//! and `libc` so the completion logic can be unit-tested against real kernel
//! sockets without the rest of the network stack.
//!
//! Platform scope: the dial itself is implemented for unix (Linux, Android,
//! macOS). Other hosts have no implementation and say so with
//! `ErrorKind::Unsupported` rather than pretending a dial is pending.

use std::io;
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

/// Result of one non-blocking connect question.
#[derive(Debug)]
pub enum Completion {
    /// The kernel has not finished the handshake. Nothing is known yet.
    Pending,
    /// The handshake succeeded. The stream is connected and usable.
    Connected,
    /// The handshake failed; this is the socket error a guest would read from
    /// `SO_ERROR`. Reported once and then remembered, so repeated polls agree.
    Failed(io::Error),
}

/// One in-progress non-blocking connect with its own deadline.
#[derive(Debug)]
pub struct NbConnect {
    stream: TcpStream,
    deadline: Instant,
    /// Memoized terminal state: `Some(Ok(()))` connected, `Some(Err(..))` failed.
    /// Holds the raw errno and kind because `io::Error` cannot be cloned.
    terminal: Option<Result<(), (Option<i32>, io::ErrorKind)>>,
}

impl NbConnect {
    /// Start a real non-blocking dial to `addr`. Returns as soon as the kernel
    /// accepts the attempt, which is normally `EINPROGRESS`. A dial the kernel
    /// rejects outright (bad address family, no route, immediate refusal) is
    /// returned as an error and no socket is leaked.
    #[cfg(unix)]
    pub fn start(addr: SocketAddr, timeout: Duration) -> io::Result<Self> {
        use std::os::fd::FromRawFd;

        let deadline = Instant::now()
            .checked_add(timeout)
            .unwrap_or_else(Instant::now);
        let domain = if addr.is_ipv4() {
            libc::AF_INET
        } else {
            libc::AF_INET6
        };
        // SAFETY: plain socket(2); the descriptor is checked before use.
        let fd = unsafe { libc::socket(domain, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is a fresh, owned stream socket, so taking ownership of it
        // in TcpStream is the only owner and it will be closed on every path.
        let stream = unsafe { TcpStream::from_raw_fd(fd) };
        if let Err(error) = stream.set_nonblocking(true) {
            return Err(error);
        }
        let mut terminal = None;
        match connect_addr(&stream, addr) {
            Ok(()) => terminal = Some(Ok(())),
            Err(error) => match error.raw_os_error() {
                // The three ways a unix kernel says "still working on it".
                Some(libc::EINPROGRESS) | Some(libc::EALREADY) | Some(libc::EINTR) => {}
                // Already connected: treat as a completed dial, not a failure.
                Some(libc::EISCONN) => terminal = Some(Ok(())),
                _ => return Err(error),
            },
        }
        Ok(Self {
            stream,
            deadline,
            terminal,
        })
    }

    /// A pending dial cannot be created on this host.
    #[cfg(not(unix))]
    pub fn start(_addr: SocketAddr, _timeout: Duration) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "non-blocking connect is implemented for unix hosts only",
        ))
    }

    /// The underlying socket, for the caller that takes over after completion.
    pub fn stream(&self) -> &TcpStream {
        &self.stream
    }

    /// Zero-wait check. Never blocks and never consumes `SO_ERROR` twice.
    pub fn poll(&mut self) -> io::Result<Completion> {
        if let Some(terminal) = self.terminal {
            return Ok(match terminal {
                Ok(()) => Completion::Connected,
                Err((code, kind)) => Completion::Failed(rebuild_error(code, kind)),
            });
        }
        if !writable(&self.stream)? {
            if Instant::now() >= self.deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "non-blocking connect did not complete before its deadline",
                ));
            }
            return Ok(Completion::Pending);
        }
        // Writable (or errored/hung up) means the handshake is over. SO_ERROR is
        // one-shot, so the answer is memoized for any later poll.
        match self.stream.take_error()? {
            Some(error) => {
                self.terminal = Some(Err((error.raw_os_error(), error.kind())));
                Ok(Completion::Failed(error))
            }
            None => {
                // Writable without a socket error: confirm a real peer exists
                // rather than inferring success from the readiness bit alone.
                if let Err(error) = self.stream.peer_addr() {
                    self.terminal = Some(Err((error.raw_os_error(), error.kind())));
                    return Ok(Completion::Failed(error));
                }
                self.terminal = Some(Ok(()));
                Ok(Completion::Connected)
            }
        }
    }

    /// Poll until the dial is terminal. Sleeps 1 ms between questions, so this
    /// is for tests and for callers that accept a short blocking wait; the
    /// guest path must use `poll` on its own schedule.
    pub fn wait(&mut self) -> io::Result<Completion> {
        loop {
            match self.poll()? {
                Completion::Pending => std::thread::sleep(Duration::from_millis(1)),
                done => return Ok(done),
            }
        }
    }
}

fn rebuild_error(code: Option<i32>, kind: io::ErrorKind) -> io::Error {
    match code {
        Some(code) => io::Error::from_raw_os_error(code),
        None => io::Error::new(kind, "connect failed"),
    }
}

/// `poll(POLLOUT)` with a zero timeout. The error and hangup bits count as
/// completion as well, so a failed dial is resolved through `SO_ERROR` on both
/// platforms instead of looking pending forever on Darwin.
#[cfg(unix)]
fn writable(stream: &TcpStream) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one initialized pollfd for a live borrowed descriptor, timeout 0.
    let ready = unsafe { libc::poll(&mut fd, 1, 0) };
    if ready < 0 {
        let error = io::Error::last_os_error();
        // A signal is not readiness; the caller asks again.
        return match error.kind() {
            io::ErrorKind::Interrupted => Ok(false),
            _ => Err(error),
        };
    }
    if ready == 0 {
        return Ok(false);
    }
    if fd.revents & libc::POLLNVAL != 0 {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok(finished(fd.revents))
}

/// The decision rule, separated so both platform shapes can be tested without
/// a Darwin kernel: Linux reports `POLLOUT|POLLHUP` for a refused connect and
/// Darwin reports `POLLHUP` alone. Either one finished the handshake.
#[cfg(unix)]
const fn finished(revents: i16) -> bool {
    revents & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP) != 0
}

#[cfg(not(unix))]
fn writable(_stream: &TcpStream) -> io::Result<bool> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "non-blocking connect is implemented for unix hosts only",
    ))
}

/// Raw `connect(2)` on an already non-blocking stream socket.
#[cfg(unix)]
fn connect_addr(stream: &TcpStream, addr: SocketAddr) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let fd = stream.as_raw_fd();
    let result = match addr {
        SocketAddr::V4(v4) => {
            let mut raw: libc::sockaddr_in = unsafe { std::mem::zeroed() };
            raw.sin_family = libc::AF_INET as libc::sa_family_t;
            raw.sin_port = v4.port().to_be();
            raw.sin_addr.s_addr = u32::from_ne_bytes(v4.ip().octets());
            // SAFETY: raw points at a fully initialized sockaddr_in of the size
            // passed; fd is a live stream socket borrowed for this call only.
            unsafe {
                libc::connect(
                    fd,
                    &raw as *const libc::sockaddr_in as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
                )
            }
        }
        SocketAddr::V6(v6) => {
            let mut raw: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
            raw.sin6_family = libc::AF_INET6 as libc::sa_family_t;
            raw.sin6_port = v6.port().to_be();
            raw.sin6_addr.s6_addr = v6.ip().octets();
            raw.sin6_scope_id = v6.scope_id();
            // SAFETY: same contract as the IPv4 arm above.
            unsafe {
                libc::connect(
                    fd,
                    &raw as *const libc::sockaddr_in6 as *const libc::sockaddr,
                    std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
                )
            }
        }
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream as Stream};
    use std::time::Duration;

    fn accept_within(listener: &TcpListener, deadline: Instant) -> Stream {
        listener.set_nonblocking(true).unwrap();
        loop {
            match listener.accept() {
                Ok((stream, _)) => return stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "peer was never accepted");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        }
    }

    /// A real loopback dial completes only when the kernel says POLLOUT, and the
    /// resulting socket carries guest bytes. Nothing here is mocked: the
    /// readiness loop is the same POLLOUT question a guest poll asks.
    #[test]
    fn loopback_connect_completes_on_pollout_and_carries_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut dial = NbConnect::start(addr, Duration::from_secs(5)).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut peer = None;
        let mut polls = 0u32;
        loop {
            match dial.poll().unwrap() {
                Completion::Pending => {
                    polls += 1;
                    assert!(Instant::now() < deadline, "loopback dial never completed");
                    if peer.is_none() {
                        // The peer side is accepted as soon as the kernel
                        // finished the handshake, not before.
                        if let Ok((stream, _)) = listener.accept() {
                            peer = Some(stream);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Completion::Connected => break,
                Completion::Failed(error) => panic!("loopback dial failed: {error}"),
            }
        }
        let mut peer = peer.unwrap_or_else(|| accept_within(&listener, deadline));
        assert_eq!(dial.stream().peer_addr().unwrap(), addr);

        dial.stream().set_nonblocking(false).unwrap();
        dial.stream().write_all(b"pollout").unwrap();
        let mut got = [0u8; 7];
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        peer.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"pollout");
        peer.write_all(b"ok").unwrap();
        let mut back = [0u8; 2];
        dial.stream().read_exact(&mut back).unwrap();
        assert_eq!(&back, b"ok");

        // Terminal state is stable and does not consume a second SO_ERROR.
        assert!(matches!(dial.poll().unwrap(), Completion::Connected));
        eprintln!("nb_connect: loopback dial completed after {polls} pending poll(s)");
    }

    /// A refused dial is also a completed connect, reported writable then
    /// resolved through SO_ERROR exactly once.
    #[test]
    fn refused_connect_completes_on_pollout_and_reports_socket_error_once() {
        // Bind and drop a listener so the port is closed but real.
        let refused = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        let mut dial = NbConnect::start(refused, Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let first = loop {
            match dial.poll() {
                Ok(Completion::Pending) => {
                    assert!(Instant::now() < deadline, "refused dial never completed");
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(done) => break done,
                Err(error) => panic!("poll failed: {error}"),
            }
        };
        let Completion::Failed(error) = first else {
            panic!("a refused loopback dial must fail, got {first:?}");
        };
        assert_eq!(
            error.kind(),
            io::ErrorKind::ConnectionRefused,
            "unexpected socket error {error:?}"
        );
        // Remembered, not re-read from a consumed SO_ERROR.
        let again = dial.poll().unwrap();
        let Completion::Failed(again) = again else {
            panic!("terminal failure must stay observable, got {again:?}");
        };
        assert_eq!(again.kind(), io::ErrorKind::ConnectionRefused);
        // A refused socket has no peer to report.
        assert!(dial.stream().peer_addr().is_err());
    }

    /// The deadline is enforced by the host, not by the guest's poll timeout.
    #[test]
    fn expired_deadline_reports_timeout_instead_of_pending_forever() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut dial = NbConnect::start(addr, Duration::ZERO).unwrap();
        // Zero timeout: a dial that has not finished yet is already late. A
        // loopback dial can complete synchronously, so accept either the honest
        // timeout or a real completion, never a silent Pending.
        match dial.poll() {
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::TimedOut),
            Ok(Completion::Connected) | Ok(Completion::Failed(_)) => {}
            Ok(Completion::Pending) => panic!("a zero deadline must not stay pending"),
        }
    }

    /// The IPv6 sockaddr path is separate code; it must complete the same way.
    #[test]
    fn ipv6_loopback_connect_completes_on_pollout() {
        let listener = match TcpListener::bind("[::1]:0") {
            Ok(listener) => listener,
            // A host without IPv6 loopback is not a failure of this code.
            Err(_) => return,
        };
        let addr = listener.local_addr().unwrap();
        let mut dial = NbConnect::start(addr, Duration::from_secs(5)).unwrap();
        let done = dial.wait().unwrap();
        assert!(
            matches!(done, Completion::Connected),
            "IPv6 loopback dial did not connect: {done:?}"
        );
        assert_eq!(dial.stream().peer_addr().unwrap(), addr);
    }

    /// Repeated dials all complete and each one is a fresh socket: no state is
    /// carried between them and no descriptor stays pending.
    #[test]
    fn repeated_dials_all_complete() {
        let runs = 32;
        let started = Instant::now();
        for run in 0..runs {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut dial = NbConnect::start(addr, Duration::from_secs(5)).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match dial.poll().unwrap() {
                    Completion::Pending => {
                        assert!(Instant::now() < deadline, "dial {run} never completed");
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Completion::Connected => break,
                    Completion::Failed(error) => panic!("dial {run} failed: {error}"),
                }
            }
            assert!(listener.accept().is_ok(), "dial {run} had no peer");
        }
        eprintln!(
            "nb_connect: {runs} sequential loopback dials completed in {:?}",
            started.elapsed()
        );
    }

    /// Both observed platform shapes count as completion, and silence does not.
    #[test]
    fn completion_rule_accepts_linux_and_darwin_shapes_but_not_silence() {
        assert!(finished(libc::POLLOUT | libc::POLLHUP)); // Linux refused
        assert!(finished(libc::POLLOUT)); // Linux/BSD connected
        assert!(finished(libc::POLLHUP)); // Darwin refused (no writability)
        assert!(finished(libc::POLLERR));
        assert!(!finished(0));
        assert!(!finished(libc::POLLIN)); // readable is not connect completion
    }

    #[test]
    fn non_unix_or_invalid_targets_do_not_invent_a_pending_dial() {
        // Family/route rejection surfaces at start, with no socket left behind.
        let unreachable_family = "0.0.0.0:0".parse::<SocketAddr>().unwrap();
        match NbConnect::start(unreachable_family, Duration::from_millis(1)) {
            Ok(mut dial) => {
                // Some kernels accept the attempt; then it must resolve, never
                // hang the caller past the deadline.
                match dial.poll() {
                    Ok(Completion::Pending) => panic!("zero-address dial stayed pending"),
                    Ok(_) => {}
                    Err(error) => assert!(
                        matches!(
                            error.kind(),
                            io::ErrorKind::TimedOut
                                | io::ErrorKind::ConnectionRefused
                                | io::ErrorKind::AddrNotAvailable
                                | io::ErrorKind::InvalidInput
                        ),
                        "unexpected error {error:?}"
                    ),
                }
            }
            Err(error) => assert!(
                matches!(
                    error.kind(),
                    io::ErrorKind::AddrNotAvailable
                        | io::ErrorKind::InvalidInput
                        | io::ErrorKind::ConnectionRefused
                ),
                "unexpected start error {error:?}"
            ),
        }
    }
}
