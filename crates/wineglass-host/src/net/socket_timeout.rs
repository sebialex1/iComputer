//! Darwin `SO_RCVTIMEO` / `SO_SNDTIMEO` translated onto real host sockets.
//!
//! A guest sets a socket timeout with
//! `setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO | SO_SNDTIMEO, &tv, sizeof(tv))`.
//! On Darwin arm64 `struct timeval` is 16 bytes: signed 64-bit `tv_sec` at
//! offset 0, signed 32-bit `tv_usec` at offset 8, four bytes of tail padding.
//! Both fields zero disables the timeout. Darwin answers a negative interval
//! with `EDOM` and a malformed option length with `EINVAL`.
//!
//! This module parses that guest payload and applies the equivalent option to
//! the host stream, so a blocking host read or write really expires instead of
//! the guest request being answered with `ENOPROTOOPT` and dropped.
//!
//! Deliberate details:
//! - The host layout is not Darwin's (Linux has a 64-bit `tv_usec`), so the
//!   fields are converted individually and never copied as raw bytes.
//! - The host side goes through `std::net::TcpStream`'s timeout setters, which
//!   issue `SO_RCVTIMEO`/`SO_SNDTIMEO` on the host. That keeps this module free
//!   of `unsafe` and of any platform socket type, and the kernel timer it
//!   arms is proven by measured expiry, not by echoing a value back.
//! - The kernel timer only fires on blocking calls. The `BoundedTcp` guest
//!   transport runs non-blocking streams, which return `EWOULDBLOCK`
//!   immediately; those callers must keep [`SocketTimeouts`] and enforce
//!   [`Deadline`] in their own wait loop. `nonblocking_stream_ignores_kernel_timeout`
//!   measures that rather than asserting it.
//! - BSD reports an expired socket timeout as `EAGAIN`/`EWOULDBLOCK`, not
//!   `ETIMEDOUT`. [`TIMEOUT_ERRNO`] records that so the guest ABI sees what a
//!   real Darwin socket would return.

use std::io;
use std::net::TcpStream;
use std::time::{Duration, Instant};

/// Darwin `SOL_SOCKET`.
pub const SOL_SOCKET: u32 = 0xffff;
/// Darwin `SO_SNDTIMEO`.
pub const SO_SNDTIMEO: u32 = 0x1005;
/// Darwin `SO_RCVTIMEO`.
pub const SO_RCVTIMEO: u32 = 0x1006;
/// `sizeof(struct timeval)` on Darwin arm64, including tail padding.
pub const DARWIN_TIMEVAL_LEN: usize = 16;

/// `io::ErrorKind` an expired socket timeout produces on a blocking BSD socket.
pub const TIMEOUT_ERRNO: io::ErrorKind = io::ErrorKind::WouldBlock;
/// Darwin error number for the same event, for the guest ABI.
pub const DARWIN_EWOULDBLOCK: u32 = 35;

/// Darwin `EINVAL`, returned for a malformed option length.
pub const EINVAL: u32 = 22;
/// Darwin `EDOM`, returned when a socket timeout is not a positive interval.
pub const EDOM: u32 = 33;
/// Darwin `ENOPROTOOPT`, returned for an option this layer does not own.
pub const ENOPROTOOPT: u32 = 42;

/// Why a guest timeout payload could not be used. Each case carries the errno
/// a guest `setsockopt` must see, so callers never invent one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutError {
    /// `level`/`name` is not `SO_RCVTIMEO` or `SO_SNDTIMEO`.
    NotTimeout,
    /// The payload was not exactly [`GuestTimeval::LEN`] bytes.
    InvalidLength,
    /// `tv_sec` or `tv_usec` was negative.
    NotPositive,
}

impl TimeoutError {
    /// The Darwin errno for this rejection.
    pub fn darwin_errno(self) -> u32 {
        match self {
            Self::NotTimeout => ENOPROTOOPT,
            Self::InvalidLength => EINVAL,
            Self::NotPositive => EDOM,
        }
    }
}

/// Which direction a guest timeout applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketTimeoutKind {
    /// `SO_RCVTIMEO`, applied to reads.
    Receive,
    /// `SO_SNDTIMEO`, applied to writes.
    Send,
}

impl SocketTimeoutKind {
    /// Map a `setsockopt` level/name pair to a timeout kind. Returns `None` for
    /// every other option so the caller keeps its normal `ENOPROTOOPT` path.
    pub fn from_setsockopt(level: u32, name: u32) -> Option<Self> {
        if level != SOL_SOCKET {
            return None;
        }
        match name {
            SO_RCVTIMEO => Some(Self::Receive),
            SO_SNDTIMEO => Some(Self::Send),
            _ => None,
        }
    }
}

/// A guest `struct timeval` taken apart into its signed fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestTimeval {
    pub secs: i64,
    pub usecs: i32,
}

impl GuestTimeval {
    /// Length of the guest payload Darwin expects for these options.
    pub const LEN: usize = DARWIN_TIMEVAL_LEN;

    /// Decode the little-endian Darwin arm64 `timeval`. The four padding bytes
    /// are ignored. A wrong length is `EINVAL`; a negative field is `EDOM`,
    /// which is what Darwin returns for a `timeval` that is not a positive
    /// interval.
    pub fn parse(bytes: &[u8]) -> Result<Self, TimeoutError> {
        if bytes.len() != Self::LEN {
            return Err(TimeoutError::InvalidLength);
        }
        let secs = i64::from_le_bytes(bytes[0..8].try_into().expect("8 bytes"));
        let usecs = i32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes"));
        if secs < 0 || usecs < 0 {
            return Err(TimeoutError::NotPositive);
        }
        Ok(Self { secs, usecs })
    }

    /// Encode back into the Darwin arm64 layout, with zeroed padding. This is
    /// what a guest `getsockopt(SO_RCVTIMEO | SO_SNDTIMEO)` must receive.
    pub fn to_darwin_bytes(self) -> [u8; DARWIN_TIMEVAL_LEN] {
        let mut buf = [0u8; DARWIN_TIMEVAL_LEN];
        buf[0..8].copy_from_slice(&self.secs.to_le_bytes());
        buf[8..12].copy_from_slice(&self.usecs.to_le_bytes());
        buf
    }

    /// Build a guest `timeval` from a host duration. Sub-microsecond precision
    /// truncates, as Darwin's storage does; nothing is rounded up into a longer
    /// wait than the guest asked for.
    pub fn from_timeout(timeout: Option<Duration>) -> Self {
        match timeout {
            None => Self { secs: 0, usecs: 0 },
            Some(duration) => Self {
                secs: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
                usecs: duration.subsec_micros() as i32,
            },
        }
    }

    /// Convert to a host `Duration`. `None` means "no timeout" (both fields
    /// zero), which is how Darwin disables the option.
    pub fn to_timeout(self) -> Option<Duration> {
        if self.secs == 0 && self.usecs == 0 {
            return None;
        }
        let secs = u64::try_from(self.secs).unwrap_or(u64::MAX);
        let micros = u64::try_from(self.usecs).unwrap_or(0);
        Some(Duration::from_secs(secs).saturating_add(Duration::from_micros(micros)))
    }
}

/// Per-socket guest timeouts, as the guest last set them. Kept beside the
/// socket rather than read back from the kernel so a non-blocking transport
/// can still honour them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SocketTimeouts {
    recv: Option<Duration>,
    send: Option<Duration>,
}

impl SocketTimeouts {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, kind: SocketTimeoutKind) -> Option<Duration> {
        match kind {
            SocketTimeoutKind::Receive => self.recv,
            SocketTimeoutKind::Send => self.send,
        }
    }

    /// Record a timeout. `None` clears it, as a zero `timeval` does on Darwin.
    pub fn set(&mut self, kind: SocketTimeoutKind, timeout: Option<Duration>) {
        match kind {
            SocketTimeoutKind::Receive => self.recv = timeout,
            SocketTimeoutKind::Send => self.send = timeout,
        }
    }

    /// The 16 bytes a guest `getsockopt` must see for this socket. An unset
    /// option reads back as a zero `timeval`, which is how Darwin reports
    /// "no timeout" rather than failing the query.
    pub fn encode(&self, kind: SocketTimeoutKind) -> [u8; DARWIN_TIMEVAL_LEN] {
        GuestTimeval::from_timeout(self.get(kind)).to_darwin_bytes()
    }

    /// Decode a guest `setsockopt` payload into `(kind, timeout)`.
    ///
    /// Every rejection carries its Darwin errno in [`TimeoutError`].
    pub fn parse_setsockopt(
        level: u32,
        name: u32,
        payload: &[u8],
    ) -> Result<(SocketTimeoutKind, Option<Duration>), TimeoutError> {
        let kind =
            SocketTimeoutKind::from_setsockopt(level, name).ok_or(TimeoutError::NotTimeout)?;
        Ok((kind, GuestTimeval::parse(payload)?.to_timeout()))
    }
}

/// Apply a guest timeout to a real host stream.
///
/// `None` clears the option, as a zero guest `timeval` asks. A guest timeout
/// that is already shorter than one microsecond rounds to the smallest
/// representable positive wait rather than to "no timeout", which would turn a
/// short deadline into an infinite one.
pub fn apply(
    stream: &TcpStream,
    kind: SocketTimeoutKind,
    timeout: Option<Duration>,
) -> io::Result<()> {
    let timeout = timeout.map(|duration| {
        if duration == Duration::ZERO {
            Duration::from_micros(1)
        } else {
            duration
        }
    });
    match kind {
        SocketTimeoutKind::Receive => stream.set_read_timeout(timeout),
        SocketTimeoutKind::Send => stream.set_write_timeout(timeout),
    }
}

/// A guest socket's remaining budget, for transports whose streams are
/// non-blocking and therefore never arm the kernel timer.
#[derive(Clone, Copy, Debug)]
pub struct Deadline(Option<Instant>);

impl Deadline {
    /// Start a deadline from a guest timeout. `None` never expires.
    pub fn new(timeout: Option<Duration>) -> Self {
        Self(timeout.map(|duration| Instant::now() + duration))
    }

    /// Time left, or `None` when there is no deadline. `Some(ZERO)` means it
    /// has passed and the guest must see `EWOULDBLOCK` immediately.
    pub fn remaining(&self) -> Option<Duration> {
        self.0.map(|at| {
            let now = Instant::now();
            if at <= now {
                Duration::ZERO
            } else {
                at - now
            }
        })
    }

    /// Whether the guest timeout has already passed.
    pub fn expired(&self) -> bool {
        self.remaining().is_some_and(|left| left == Duration::ZERO)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn darwin_timeval(secs: i64, usecs: i32) -> [u8; DARWIN_TIMEVAL_LEN] {
        let mut buf = [0u8; DARWIN_TIMEVAL_LEN];
        buf[0..8].copy_from_slice(&secs.to_le_bytes());
        buf[8..12].copy_from_slice(&usecs.to_le_bytes());
        // bytes 12..16 are the padding the parser must ignore.
        buf[12..16].fill(0xff);
        buf
    }

    /// A connected pair against a real host listener. The peer runs `peer`
    /// with its end of the connection.
    fn pair(
        peer: impl FnOnce(std::net::TcpStream) + Send + 'static,
    ) -> (TcpStream, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            peer(stream);
        });
        (TcpStream::connect(addr).unwrap(), handle)
    }

    #[test]
    fn parses_the_darwin_arm64_timeval_layout() {
        let raw = darwin_timeval(1, 500_000);
        let tv = GuestTimeval::parse(&raw).unwrap();
        assert_eq!(
            tv,
            GuestTimeval {
                secs: 1,
                usecs: 500_000
            }
        );
        assert_eq!(tv.to_timeout(), Some(Duration::from_millis(1500)));

        // Padding must not leak into tv_usec.
        assert_eq!(GuestTimeval::parse(&darwin_timeval(0, 1)).unwrap().usecs, 1);

        // Zero disables the timeout on Darwin.
        assert_eq!(
            GuestTimeval::parse(&darwin_timeval(0, 0))
                .unwrap()
                .to_timeout(),
            None
        );

        // Negative fields are EDOM on Darwin; a wrong length is EINVAL.
        for bad in [darwin_timeval(-1, 0), darwin_timeval(0, -5)] {
            assert_eq!(
                GuestTimeval::parse(&bad).unwrap_err(),
                TimeoutError::NotPositive
            );
            assert_eq!(GuestTimeval::parse(&bad).unwrap_err().darwin_errno(), EDOM);
        }
        for len in [0usize, 8, 15, 17, 32] {
            assert_eq!(
                GuestTimeval::parse(&vec![0u8; len]).unwrap_err(),
                TimeoutError::InvalidLength,
                "len {len}"
            );
        }
    }

    #[test]
    fn maps_only_the_two_darwin_socket_timeout_options() {
        assert_eq!(
            SocketTimeoutKind::from_setsockopt(SOL_SOCKET, SO_RCVTIMEO),
            Some(SocketTimeoutKind::Receive)
        );
        assert_eq!(
            SocketTimeoutKind::from_setsockopt(SOL_SOCKET, SO_SNDTIMEO),
            Some(SocketTimeoutKind::Send)
        );
        // Wrong level (IPPROTO_TCP), or a different socket option, is not ours.
        assert_eq!(SocketTimeoutKind::from_setsockopt(6, SO_RCVTIMEO), None);
        assert_eq!(SocketTimeoutKind::from_setsockopt(SOL_SOCKET, 0x1001), None);
    }

    #[test]
    fn decodes_a_guest_setsockopt_payload_and_rejects_a_short_one() {
        let raw = darwin_timeval(2, 250_000);
        let (kind, timeout) =
            SocketTimeouts::parse_setsockopt(SOL_SOCKET, SO_RCVTIMEO, &raw).unwrap();
        assert_eq!(kind, SocketTimeoutKind::Receive);
        assert_eq!(timeout, Some(Duration::from_millis(2250)));

        // A guest passing sizeof(struct timeval) as 8 must see EINVAL, not a
        // silently truncated deadline.
        let short =
            SocketTimeouts::parse_setsockopt(SOL_SOCKET, SO_SNDTIMEO, &raw[..8]).unwrap_err();
        assert_eq!(short, TimeoutError::InvalidLength);
        assert_eq!(short.darwin_errno(), EINVAL);

        // An option this layer does not own keeps its ENOPROTOOPT path.
        let other = SocketTimeouts::parse_setsockopt(SOL_SOCKET, 0x1001, &raw).unwrap_err();
        assert_eq!(other, TimeoutError::NotTimeout);
        assert_eq!(other.darwin_errno(), ENOPROTOOPT);

        let mut timeouts = SocketTimeouts::new();
        assert_eq!(timeouts.get(SocketTimeoutKind::Receive), None);
        timeouts.set(SocketTimeoutKind::Receive, timeout);
        assert_eq!(timeouts.get(SocketTimeoutKind::Receive), timeout);
        timeouts.set(SocketTimeoutKind::Receive, None);
        assert_eq!(timeouts.get(SocketTimeoutKind::Receive), None);
    }

    /// Real host socket pair, real kernel timer. A blocking read on a socket
    /// that never receives data must give up after the guest timeout, and the
    /// wait must track the value the guest asked for at two different sizes.
    #[test]
    fn blocking_read_expires_after_the_guest_timeout() {
        for (usecs, low, high) in [(150_000, 120u64, 650u64), (400_000, 340, 1000)] {
            let (mut stream, peer) = pair(|_stream| {
                // Hold the connection open and silent past both timeouts.
                std::thread::sleep(Duration::from_millis(1100));
            });
            let (kind, timeout) = SocketTimeouts::parse_setsockopt(
                SOL_SOCKET,
                SO_RCVTIMEO,
                &darwin_timeval(0, usecs),
            )
            .unwrap();
            assert_eq!(kind, SocketTimeoutKind::Receive);
            apply(&stream, kind, timeout).unwrap();

            let mut buf = [0u8; 8];
            let started = Instant::now();
            let result = stream.read(&mut buf);
            let elapsed = started.elapsed();
            let error = result.unwrap_err();
            assert_eq!(error.kind(), TIMEOUT_ERRNO, "{usecs}us: {error:?}");
            assert_eq!(DARWIN_EWOULDBLOCK, 35);
            let ms = elapsed.as_millis() as u64;
            assert!(
                (low..high).contains(&ms),
                "{usecs}us timeout expired after {ms}ms, expected {low}..{high}ms"
            );
            println!("guest SO_RCVTIMEO {usecs}us -> read failed after {ms}ms with {error:?}");
            drop(stream);
            peer.join().unwrap();
        }
    }

    /// The send side must reach the kernel too: a peer that accepts and never
    /// reads eventually fills the window, and the next write must fail with
    /// EWOULDBLOCK instead of blocking forever.
    #[test]
    fn blocking_send_expires_after_the_guest_timeout() {
        let (mut stream, peer) = pair(|_stream| {
            // Never read: let the peer's receive window close up.
            std::thread::sleep(Duration::from_millis(1500));
        });
        let (kind, timeout) =
            SocketTimeouts::parse_setsockopt(SOL_SOCKET, SO_SNDTIMEO, &darwin_timeval(0, 200_000))
                .unwrap();
        assert_eq!(kind, SocketTimeoutKind::Send);
        apply(&stream, kind, timeout).unwrap();

        let chunk = vec![0u8; 64 * 1024];
        let started = Instant::now();
        let mut sent = 0usize;
        let error = loop {
            match stream.write(&chunk) {
                Ok(n) => sent += n,
                Err(e) => break e,
            }
            assert!(
                sent < 64 * 1024 * 1024,
                "peer never applied backpressure after {sent} bytes"
            );
        };
        let elapsed = started.elapsed();
        assert_eq!(error.kind(), TIMEOUT_ERRNO, "{error:?}");
        assert!(
            elapsed >= Duration::from_millis(150),
            "send gave up after {elapsed:?}, before the 200ms guest timeout"
        );
        println!("send timeout fired after {elapsed:?} with {sent} bytes buffered");
        drop(stream);
        peer.join().unwrap();
    }

    /// A disabled timeout must really block until data arrives, proving the
    /// option is cleared rather than left at a small default.
    #[test]
    fn cleared_timeout_waits_for_data() {
        let (mut stream, peer) = pair(|mut stream| {
            std::thread::sleep(Duration::from_millis(80));
            stream.write_all(b"ok").unwrap();
        });
        apply(&stream, SocketTimeoutKind::Receive, None).unwrap();
        let mut buf = [0u8; 2];
        let started = Instant::now();
        stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ok");
        assert!(
            started.elapsed() >= Duration::from_millis(50),
            "read returned before the peer sent: {:?}",
            started.elapsed()
        );
        println!(
            "cleared timeout waited {:?} for the peer's 80ms delayed write",
            started.elapsed()
        );
        peer.join().unwrap();
    }

    /// Documents the measured limitation behind the integration note: the
    /// kernel timer does not fire on a non-blocking stream, so a transport
    /// that sets O_NONBLOCK must enforce the guest deadline itself.
    #[test]
    fn nonblocking_stream_ignores_kernel_timeout() {
        let (mut stream, peer) = pair(|_stream| {
            std::thread::sleep(Duration::from_millis(400));
        });
        stream.set_nonblocking(true).unwrap();
        apply(
            &stream,
            SocketTimeoutKind::Receive,
            Some(Duration::from_millis(150)),
        )
        .unwrap();
        let mut buf = [0u8; 8];
        let started = Instant::now();
        let error = stream.read(&mut buf).unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(error.kind(), TIMEOUT_ERRNO);
        assert!(
            elapsed < Duration::from_millis(80),
            "non-blocking read waited {elapsed:?}; expected an immediate EWOULDBLOCK"
        );
        println!("non-blocking read with 150ms SO_RCVTIMEO returned in {elapsed:?}");
        peer.join().unwrap();
    }

    /// `getsockopt` must hand the guest exactly what it set, in Darwin's
    /// layout, and a zero `timeval` for an option that was never set.
    #[test]
    fn encodes_the_guest_getsockopt_payload() {
        let mut timeouts = SocketTimeouts::new();
        // Unset reads back as all zeros, not as an error.
        assert_eq!(timeouts.encode(SocketTimeoutKind::Receive), [0u8; 16]);

        let (kind, timeout) =
            SocketTimeouts::parse_setsockopt(SOL_SOCKET, SO_RCVTIMEO, &darwin_timeval(2, 250_000))
                .unwrap();
        timeouts.set(kind, timeout);

        let encoded = timeouts.encode(SocketTimeoutKind::Receive);
        // Padding bytes are zero, not the 0xff the parser had to ignore.
        assert_eq!(&encoded[12..16], &[0u8; 4]);
        assert_eq!(
            GuestTimeval::parse(&encoded).unwrap(),
            GuestTimeval {
                secs: 2,
                usecs: 250_000
            }
        );
        assert_eq!(GuestTimeval::parse(&encoded).unwrap().to_timeout(), timeout);

        // The other direction is untouched by this setting.
        assert_eq!(timeouts.encode(SocketTimeoutKind::Send), [0u8; 16]);

        // Sub-microsecond precision truncates instead of growing the wait.
        assert_eq!(
            GuestTimeval::from_timeout(Some(Duration::from_nanos(1_999))),
            GuestTimeval { secs: 0, usecs: 1 }
        );
        // Very large durations saturate rather than wrapping negative.
        assert_eq!(
            GuestTimeval::from_timeout(Some(Duration::from_secs(u64::MAX))),
            GuestTimeval {
                secs: i64::MAX,
                usecs: 0
            }
        );
    }

    /// The deadline helper the non-blocking transport uses instead of the
    /// kernel timer.
    #[test]
    fn deadline_reports_remaining_time_and_expiry() {
        let open = Deadline::new(None);
        assert_eq!(open.remaining(), None);
        assert!(!open.expired());

        let timed = Deadline::new(Some(Duration::from_millis(100)));
        let left = timed.remaining().unwrap();
        assert!(
            left <= Duration::from_millis(100) && left > Duration::from_millis(50),
            "{left:?}"
        );
        assert!(!timed.expired());

        let short = Deadline::new(Some(Duration::from_micros(1)));
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(short.remaining(), Some(Duration::ZERO));
        assert!(short.expired());
    }
}
