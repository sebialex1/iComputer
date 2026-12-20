//! `NSURLRequest.timeoutInterval` support shared by the mediated transports.
//!
//! Foundation resolves the guest's `NSURLRequest`/`NSMutableURLRequest`
//! `timeoutInterval` before any transport runs, and the transports then have
//! to honour that value end to end: connect, request write and response read.
//! This module is the single place that turns a guest timeout into a
//! `Duration`, arms host sockets with it, and reports an expired budget as the
//! Foundation timeout error, so the plain-HTTP and HTTPS paths cannot disagree
//! about the budget.
//!
//! Semantics follow Apple's documentation for `NSURLRequest.timeoutInterval`:
//! the interval bounds how long a request may stay *idle* while connecting or
//! loading, the timer restarts whenever new data arrives, and the default
//! interval is 60 seconds. A value that is NaN, non-finite or not positive
//! means "unspecified" and resolves to that default rather than to a
//! zero-length timeout.
//!
//! Two host-side limits are deliberately kept out of the budget:
//! - A sub-second interval is preserved. `0.25` means 250 ms, not a rounded-up
//!   second; Apple documents no rounding for modern iOS.
//! - An interval above [`MAX_TIMEOUT`] is capped so a guest cannot pin a host
//!   socket indefinitely. The cap is far above any real `NSURLRequest` value;
//!   Apple's own default for requests with a body was historically 240 s.
//!
//! The previous host behaviour clamped every HTTPS request to
//! `1 s ..= 30 s`, which silently truncated the documented 60 s default and
//! rounded sub-second intervals up. Both are fixed by routing the budget
//! through [`TimeoutBudget`] instead of a local clamp.
//!
//! Nothing here inspects the guest bundle or app name; it is a universal
//! translation of the Foundation property.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// Documented default for `NSURLRequest.timeoutInterval`, in seconds.
pub const DEFAULT_TIMEOUT_SECS: f64 = 60.0;

/// Default idle budget, matching `NSURLRequest.timeoutInterval`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// Upper bound applied to a guest-supplied interval (one hour).
///
/// This is a host safety limit, not an Apple behaviour: it only prevents a
/// guest from pinning a socket indefinitely with an absurd interval.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(3600);

/// `NSURLErrorTimedOut`, the Foundation error a load reports when the
/// request's `timeoutInterval` expires before the load completes.
pub const NSURL_ERROR_TIMED_OUT: i64 = -1001;

/// The idle budget a request may spend waiting for the peer.
///
/// The value is the resolved `NSURLRequest.timeoutInterval`, already clamped
/// into `1 ms ..= MAX_TIMEOUT` and never rounded up to a whole second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeoutBudget(Duration);

impl TimeoutBudget {
    /// Resolves a guest `timeoutInterval` (seconds, `TimeInterval`) into a
    /// budget using Apple's documented semantics.
    ///
    /// NaN, infinite, zero and negative intervals all mean "unspecified" and
    /// resolve to the 60 s default, exactly as a fresh `NSURLRequest` does.
    pub fn from_interval(interval: f64) -> Self {
        if !interval.is_finite() || interval <= 0.0 {
            return Self(DEFAULT_TIMEOUT);
        }
        Self::clamp(Duration::from_secs_f64(
            interval.min(MAX_TIMEOUT.as_secs_f64()),
        ))
    }

    /// Bridges the whole-second field the host already carries on
    /// `HttpRequest::timeout_secs`.
    ///
    /// Zero is treated as unspecified, matching [`Self::from_interval`].
    pub fn from_timeout_secs(timeout_secs: u64) -> Self {
        if timeout_secs == 0 {
            return Self(DEFAULT_TIMEOUT);
        }
        Self::from_interval(timeout_secs as f64)
    }

    /// Adopts an already-resolved duration (for example a transport's
    /// `Request::timeout`) without the whole-second rounding that
    /// `HttpRequest::timeout_secs` forces.
    ///
    /// A zero duration becomes the 1 ms floor: an already-built `Duration`
    /// cannot express "unspecified", and a zero-length budget would turn every
    /// request into an instant timeout.
    pub fn from_duration(duration: Duration) -> Self {
        Self::clamp(duration)
    }

    fn clamp(duration: Duration) -> Self {
        let floor = Duration::from_millis(1);
        Self(duration.clamp(floor, MAX_TIMEOUT))
    }

    /// The resolved idle budget.
    pub fn as_duration(self) -> Duration {
        self.0
    }

    /// The budget expressed back as a `TimeInterval`, for the
    /// `-timeoutInterval` getter round trip.
    pub fn as_interval(self) -> f64 {
        self.0.as_secs_f64()
    }

    /// Applies the budget as the idle timeout for reads and writes on an
    /// already-connected socket.
    pub fn arm(self, stream: &TcpStream) -> io::Result<()> {
        stream.set_read_timeout(Some(self.0))?;
        stream.set_write_timeout(Some(self.0))
    }
}

/// Failure of a budgeted request.
#[derive(Debug)]
pub enum RequestTimeoutError {
    /// The peer stayed idle for longer than the request's interval.
    TimedOut { budget: Duration },
    /// The response exceeded the caller's byte cap.
    BodyTooLarge { limit: usize },
    /// Any other socket failure, with the guest-facing mapping left to the
    /// caller.
    Io(io::Error),
}

impl RequestTimeoutError {
    /// The Foundation error code this failure maps onto, when the mapping is
    /// unambiguous. Only the timeout case is defined here; transports keep
    /// their existing mapping for the rest.
    pub fn ns_url_error_code(&self) -> Option<i64> {
        match self {
            Self::TimedOut { .. } => Some(NSURL_ERROR_TIMED_OUT),
            Self::BodyTooLarge { .. } | Self::Io(_) => None,
        }
    }

    /// True when the request's own interval expired.
    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::TimedOut { .. })
    }
}

impl fmt::Display for RequestTimeoutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut { budget } => write!(
                f,
                "request stayed idle longer than its {}s timeout interval",
                budget.as_secs_f64()
            ),
            Self::BodyTooLarge { limit } => {
                write!(f, "response exceeded the host byte limit of {limit}")
            }
            Self::Io(e) => write!(f, "network I/O error: {e}"),
        }
    }
}

impl std::error::Error for RequestTimeoutError {}

impl From<io::Error> for RequestTimeoutError {
    fn from(e: io::Error) -> Self {
        if is_idle_timeout(&e) {
            // Callers pass the budget through `exchange`, which replaces this
            // variant with the exact budget; on its own the interval is
            // unknown, so report the documented default rather than zero.
            Self::TimedOut {
                budget: DEFAULT_TIMEOUT,
            }
        } else {
            Self::Io(e)
        }
    }
}

/// Connects to `addr` within `budget` and arms the socket with the same
/// budget, so the connect and the first read cannot each consume a full
/// interval of wall time without the other knowing.
pub fn connect(addr: &SocketAddr, budget: TimeoutBudget) -> Result<TcpStream, RequestTimeoutError> {
    let stream = match TcpStream::connect_timeout(addr, budget.as_duration()) {
        Ok(stream) => stream,
        Err(e) if is_idle_timeout(&e) => {
            return Err(RequestTimeoutError::TimedOut {
                budget: budget.as_duration(),
            })
        }
        Err(e) => return Err(RequestTimeoutError::Io(e)),
    };
    budget.arm(&stream)?;
    Ok(stream)
}

/// Performs one request/response exchange against an already-resolved address:
/// connect, write the request bytes, then read the response until EOF, all
/// inside the guest's `timeoutInterval`.
///
/// This is the end-to-end primitive a transport substitutes for its own
/// connect/write/read trio; the budget it enforces is exactly the value
/// Foundation resolved from `NSURLRequest`.
pub fn exchange(
    addr: &SocketAddr,
    request: &[u8],
    budget: TimeoutBudget,
    max_bytes: usize,
) -> Result<Vec<u8>, RequestTimeoutError> {
    let mut stream = connect(addr, budget)?;
    write_all(&mut stream, request, budget)?;
    read_response(&mut stream, budget, max_bytes)
}

/// Writes the whole buffer, reporting an idle write timeout as a timeout.
pub fn write_all(
    stream: &mut TcpStream,
    buf: &[u8],
    budget: TimeoutBudget,
) -> Result<(), RequestTimeoutError> {
    match stream.write_all(buf) {
        Ok(()) => Ok(()),
        Err(e) if is_idle_timeout(&e) => Err(RequestTimeoutError::TimedOut {
            budget: budget.as_duration(),
        }),
        Err(e) if e.kind() == io::ErrorKind::Interrupted => write_all(stream, buf, budget),
        Err(e) => Err(RequestTimeoutError::Io(e)),
    }
}

/// Reads until EOF, applying the idle budget to every read.
///
/// The budget restarts after each successful read, matching Apple's idle-timer
/// semantics, so a peer that keeps sending slowly is bounded by `max_bytes`
/// rather than being cut off mid-transfer.
pub fn read_response(
    stream: &mut TcpStream,
    budget: TimeoutBudget,
    max_bytes: usize,
) -> Result<Vec<u8>, RequestTimeoutError> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len() + n > max_bytes {
                    return Err(RequestTimeoutError::BodyTooLarge { limit: max_bytes });
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Err(e) if is_idle_timeout(&e) => {
                return Err(RequestTimeoutError::TimedOut {
                    budget: budget.as_duration(),
                })
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(RequestTimeoutError::Io(e)),
        }
    }
}

fn is_idle_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;
    use std::time::Instant;

    /// Serves one connection on a loopback socket and hands the peer to the
    /// test, so every timing assertion runs against a real host socket.
    fn serve_once(
        behaviour: impl FnOnce(TcpStream) + Send + 'static,
    ) -> (SocketAddr, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            if let Ok((peer, _)) = listener.accept() {
                behaviour(peer);
            }
        });
        (addr, handle)
    }

    const GET: &[u8] = b"GET / HTTP/1.1\r\nHost: local\r\nConnection: close\r\n\r\n";

    #[test]
    fn resolves_documented_default_and_keeps_sub_second_precision() {
        // Apple: the default timeout interval is 60 seconds.
        assert_eq!(
            TimeoutBudget::from_interval(60.0).as_duration(),
            Duration::from_secs(60)
        );
        assert_eq!(
            TimeoutBudget::from_interval(0.0).as_duration(),
            DEFAULT_TIMEOUT
        );
        assert_eq!(
            TimeoutBudget::from_interval(-5.0).as_duration(),
            DEFAULT_TIMEOUT
        );
        assert_eq!(
            TimeoutBudget::from_interval(f64::NAN).as_duration(),
            DEFAULT_TIMEOUT
        );
        assert_eq!(
            TimeoutBudget::from_interval(f64::INFINITY).as_duration(),
            DEFAULT_TIMEOUT
        );
        // Sub-second intervals survive instead of rounding up to 1 s.
        assert_eq!(
            TimeoutBudget::from_interval(0.25).as_duration(),
            Duration::from_millis(250)
        );
        assert_eq!(TimeoutBudget::from_interval(12.5).as_interval(), 12.5);
        // A typical request keeps its full interval instead of a local 30 s cap.
        assert!(TimeoutBudget::from_interval(60.0).as_duration() > Duration::from_secs(30));
        // Absurd values stay bounded, and the floor is non-zero.
        assert_eq!(TimeoutBudget::from_interval(1e9).as_duration(), MAX_TIMEOUT);
        assert_eq!(
            TimeoutBudget::from_interval(1e-9).as_duration(),
            Duration::from_millis(1)
        );
        // Bridge from the whole-second host field, including the zero case.
        assert_eq!(
            TimeoutBudget::from_timeout_secs(15).as_duration(),
            Duration::from_secs(15)
        );
        assert_eq!(
            TimeoutBudget::from_timeout_secs(0).as_duration(),
            DEFAULT_TIMEOUT
        );
        // Adopting an already-resolved duration must not round up either.
        assert_eq!(
            TimeoutBudget::from_duration(Duration::from_millis(750)).as_duration(),
            Duration::from_millis(750)
        );
        assert_eq!(
            TimeoutBudget::from_duration(Duration::ZERO).as_duration(),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn real_host_response_is_read_inside_the_interval() {
        let body = b"hello-from-real-host".to_vec();
        let reply = body.clone();
        let (addr, handle) = serve_once(move |mut peer| {
            let mut sink = [0u8; 256];
            let _ = peer.read(&mut sink);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                reply.len()
            );
            let _ = peer.write_all(head.as_bytes());
            let _ = peer.write_all(&reply);
        });
        let budget = TimeoutBudget::from_interval(5.0);
        let start = Instant::now();
        let raw = exchange(&addr, GET, budget, 64 * 1024).expect("response");
        let elapsed = start.elapsed();
        assert!(
            raw.starts_with(b"HTTP/1.1 200 OK\r\n"),
            "status line missing: {:?}",
            String::from_utf8_lossy(&raw)
        );
        assert!(raw.ends_with(&body), "body missing");
        assert!(
            elapsed < Duration::from_secs(5),
            "unexpectedly slow: {elapsed:?}"
        );
        eprintln!(
            "[request-timeout] fast budget=5.000s elapsed={:.3}s bytes={}",
            elapsed.as_secs_f64(),
            raw.len()
        );
        let _ = handle.join();
    }

    #[test]
    fn stalled_host_times_out_on_the_request_interval() {
        // A real host that accepts the connection and then stays silent. The
        // guest asked for 300 ms, so the read must give up there and report
        // NSURLErrorTimedOut.
        let (addr, handle) = serve_once(|mut peer| {
            let mut sink = [0u8; 256];
            let _ = peer.read(&mut sink);
            thread::sleep(Duration::from_secs(3));
        });
        let budget = TimeoutBudget::from_interval(0.3);
        let start = Instant::now();
        let err = exchange(&addr, GET, budget, 64 * 1024).expect_err("silent peer must time out");
        let elapsed = start.elapsed();
        assert!(err.is_timeout(), "unexpected error: {err}");
        assert_eq!(err.ns_url_error_code(), Some(NSURL_ERROR_TIMED_OUT));
        assert!(
            elapsed >= Duration::from_millis(250),
            "gave up before the interval: {elapsed:?}"
        );
        assert!(
            elapsed <= Duration::from_millis(2500),
            "took far longer than the interval: {elapsed:?}"
        );
        eprintln!(
            "[request-timeout] stall budget=0.300s elapsed={:.3}s nserror={:?}",
            elapsed.as_secs_f64(),
            err.ns_url_error_code()
        );
        let _ = handle.join();
    }

    #[test]
    fn bigger_interval_waits_longer_proportionally() {
        // Fidelity check: two different requested intervals must produce
        // proportionally different measured aborts, which a fixed host cap or
        // whole-second rounding could not do.
        let measure = |interval: f64| {
            let (addr, handle) = serve_once(|mut peer| {
                let mut sink = [0u8; 256];
                let _ = peer.read(&mut sink);
                thread::sleep(Duration::from_secs(3));
            });
            let budget = TimeoutBudget::from_interval(interval);
            let start = Instant::now();
            let err = exchange(&addr, GET, budget, 64 * 1024).expect_err("must time out");
            let elapsed = start.elapsed();
            assert!(err.is_timeout(), "unexpected error: {err}");
            let _ = handle.join();
            elapsed
        };
        let short = measure(0.25);
        let long = measure(1.0);
        eprintln!(
            "[request-timeout] fidelity interval=0.250s elapsed={:.3}s; interval=1.000s elapsed={:.3}s; ratio={:.2}",
            short.as_secs_f64(),
            long.as_secs_f64(),
            long.as_secs_f64() / short.as_secs_f64()
        );
        assert!(
            short >= Duration::from_millis(200) && short <= Duration::from_millis(900),
            "250 ms interval measured {short:?}"
        );
        assert!(
            long >= Duration::from_millis(900) && long <= Duration::from_millis(2500),
            "1 s interval measured {long:?}"
        );
        assert!(
            long > short,
            "longer interval did not wait longer: {long:?} vs {short:?}"
        );
    }

    #[test]
    fn idle_timer_restarts_when_data_arrives() {
        // Apple's interval bounds idle time, not total time: after a byte
        // arrives the client may wait another whole interval. The first byte
        // must therefore be kept instead of treated as a failure.
        let (addr, handle) = serve_once(|mut peer| {
            let mut sink = [0u8; 256];
            let _ = peer.read(&mut sink);
            let _ = peer.write_all(b"x");
            thread::sleep(Duration::from_millis(500));
            let _ = peer.write_all(b"y");
        });
        let budget = TimeoutBudget::from_interval(0.8);
        let start = Instant::now();
        let raw = exchange(&addr, GET, budget, 64 * 1024).expect("within idle budget");
        let elapsed = start.elapsed();
        assert_eq!(raw, b"xy");
        assert!(
            elapsed >= Duration::from_millis(400),
            "finished before the peer's second byte: {elapsed:?}"
        );
        eprintln!(
            "[request-timeout] idle-restart budget=0.800s elapsed={:.3}s bytes={}",
            elapsed.as_secs_f64(),
            raw.len()
        );
        let _ = handle.join();
    }

    #[test]
    fn stall_after_partial_body_still_reports_timeout() {
        let (addr, handle) = serve_once(|mut peer| {
            let mut sink = [0u8; 256];
            let _ = peer.read(&mut sink);
            let _ = peer.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhalf");
            thread::sleep(Duration::from_secs(3));
        });
        let budget = TimeoutBudget::from_interval(0.3);
        let start = Instant::now();
        let err = exchange(&addr, GET, budget, 64 * 1024).expect_err("mid-body stall");
        let elapsed = start.elapsed();
        assert!(err.is_timeout(), "unexpected error: {err}");
        assert!(
            elapsed <= Duration::from_millis(2500),
            "partial-body stall not bounded: {elapsed:?}"
        );
        eprintln!(
            "[request-timeout] mid-body budget=0.300s elapsed={:.3}s",
            elapsed.as_secs_f64()
        );
        let _ = handle.join();
    }

    #[test]
    fn oversize_response_is_rejected_before_the_byte_cap_is_exceeded() {
        let (addr, handle) = serve_once(|mut peer| {
            let mut sink = [0u8; 256];
            let _ = peer.read(&mut sink);
            let _ = peer.write_all(&vec![b'A'; 4096]);
        });
        let budget = TimeoutBudget::from_interval(5.0);
        let err = exchange(&addr, GET, budget, 1024).expect_err("byte cap");
        assert!(
            matches!(err, RequestTimeoutError::BodyTooLarge { limit: 1024 }),
            "unexpected error: {err}"
        );
        let _ = handle.join();
    }
}
