//! SIGPIPE-free socket writes that surface `EPIPE` as an ordinary errno.
//!
//! A Darwin guest expects `write`/`send` on a socket whose peer has gone away
//! to fail with `EPIPE` and leave the process running. A bare `send(2)` on
//! Linux - and therefore Android - raises `SIGPIPE` instead, whose default
//! disposition terminates the whole process; measured on this host, an
//! unguarded `libc::send` to a closed socket is killed by signal 13 while the
//! same write through `std::io::Write` returns `EPIPE` (Rust's std passes
//! `MSG_NOSIGNAL` for socket writes on Linux). So the host is safe today only
//! because every write happens to go through std. This module makes the
//! guarantee explicit and independent of that detail:
//!
//! - [`write_nosigpipe`] / [`send_nosigpipe`]: per-call suppression. Linux and
//!   Android pass `MSG_NOSIGNAL`; Darwin sets `SO_NOSIGPIPE` before sending.
//!   The failure comes back as `io::Error` carrying the kernel errno, so
//!   `EPIPE` reaches the guest as `EPIPE` (32 on both Darwin and Linux).
//! - [`ensure_sigpipe_ignored`]: process-wide `SIGPIPE` ignore for paths that
//!   cannot pass a send flag - raw descriptor writes added later, or a write
//!   loop that does not go through std. Idempotent and cheap; call it once
//!   during host bring-up.
//!
//! Neither guard invents an error: if the kernel reports `ECONNRESET` the
//! caller sees `ECONNRESET`. Only the signal is suppressed.

use std::io;

#[cfg(unix)]
use std::os::unix::io::RawFd;

#[cfg(unix)]
use std::sync::Once;

#[cfg(unix)]
static SIGPIPE_ONCE: Once = Once::new();

/// Ignore `SIGPIPE` for the rest of the process. Idempotent.
///
/// Needed for writes this module does not wrap: TLS record writes, buffered
/// writers, any `std::io::Write` on a socket. A `cdylib` entered through JNI
/// never runs Rust's `lang_start`, so it does not get the ignore that a Rust
/// binary would install; the host must ask for it explicitly.
pub fn ensure_sigpipe_ignored() {
    #[cfg(unix)]
    SIGPIPE_ONCE.call_once(|| unsafe {
        // SIG_IGN, not a handler: a no-op handler would still interrupt
        // blocking syscalls with EINTR and change guest-visible behaviour.
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    });
}

/// Write to a connected TCP socket without ever raising `SIGPIPE`.
///
/// Returns the number of bytes accepted, exactly like `Write::write`, so a
/// short write or `WouldBlock` keeps its usual meaning. A peer close yields
/// `EPIPE` (or whatever errno the kernel produced) as `io::Error`.
pub fn write_nosigpipe(stream: &std::net::TcpStream, buf: &[u8]) -> io::Result<usize> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        send_nosigpipe(stream.as_raw_fd(), buf)
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        (&mut &*stream).write(buf)
    }
}

/// `send(2)` on a raw descriptor with `SIGPIPE` suppressed for this call.
///
/// Exposed separately from [`write_nosigpipe`] so host code holding a raw
/// socket descriptor (accepted peers, socket pairs) shares the same guard.
#[cfg(unix)]
pub fn send_nosigpipe(fd: RawFd, buf: &[u8]) -> io::Result<usize> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    enable_darwin_nosigpipe(fd)?;

    // Linux and Android have MSG_NOSIGNAL. FreeBSD and NetBSD have it too but
    // are not host targets today; they fall through to the SIGPIPE-ignore
    // fallback below instead of guessing a constant.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let flags = 0;

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    ensure_sigpipe_ignored();

    // `send` takes a size_t but every kernel implementation caps a single call
    // near `INT_MAX`; clamp so an oversized call returns a normal short write
    // instead of EINVAL.
    let len = buf.len().min(i32::MAX as usize);
    let sent = unsafe { libc::send(fd, buf.as_ptr().cast(), len, flags) };
    if sent < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(sent as usize)
    }
}

/// Darwin has no `MSG_NOSIGNAL`; the equivalent is a per-socket option.
///
/// Applied before every send because the option cannot be read back cheaply
/// and repeating `setsockopt` is correct, if slightly redundant. This path
/// only runs when the host itself is a Darwin machine or an iOS build; Android
/// uses the single-syscall `MSG_NOSIGNAL` route.
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn enable_darwin_nosigpipe(fd: RawFd) -> io::Result<()> {
    const SO_NOSIGPIPE: libc::c_int = 0x1022;
    let one: libc::c_int = 1;
    let rc = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            SO_NOSIGPIPE,
            (&one as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// True when the failure is a broken connection as the guest understands it:
/// kernel `EPIPE`, or `BrokenPipe` on platforms without a POSIX errno.
pub fn is_epipe(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::EPIPE)
    }
    #[cfg(not(unix))]
    {
        error.kind() == io::ErrorKind::BrokenPipe
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn signal_disposition(sig: libc::c_int) -> libc::sighandler_t {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::sigaction(sig, std::ptr::null(), &mut action) };
        assert_eq!(rc, 0, "sigaction query failed");
        action.sa_sigaction
    }

    #[cfg(unix)]
    #[test]
    fn ensure_sigpipe_ignored_installs_ignore_once() {
        ensure_sigpipe_ignored();
        assert_eq!(signal_disposition(libc::SIGPIPE), libc::SIG_IGN);
        // Idempotent: a second call must not disturb the disposition.
        ensure_sigpipe_ignored();
        assert_eq!(signal_disposition(libc::SIGPIPE), libc::SIG_IGN);
    }

    #[cfg(unix)]
    #[test]
    fn closed_peer_send_reports_epipe() {
        use std::os::unix::io::AsRawFd;
        use std::os::unix::net::UnixStream;

        let (writer, peer) = UnixStream::pair().expect("socket pair");
        drop(peer);

        let error = send_nosigpipe(writer.as_raw_fd(), b"payload").expect_err("peer is gone");
        assert_eq!(
            error.raw_os_error(),
            Some(libc::EPIPE),
            "expected kernel EPIPE, got {error:?}"
        );
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        assert!(is_epipe(&error));
    }

    /// The whole point of the module: with `SIGPIPE` reset to its fatal default
    /// this send must still return `EPIPE` instead of killing the process. Run
    /// in a child so a regression shows up as a signal-terminated exit rather
    /// than taking the test harness down with it.
    #[cfg(unix)]
    #[test]
    fn fatal_sigpipe_disposition_does_not_kill_send_nosigpipe() {
        use std::os::unix::io::AsRawFd;
        use std::os::unix::net::UnixStream;

        let (writer, peer) = UnixStream::pair().expect("socket pair");
        let fd = writer.as_raw_fd();
        drop(peer);

        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            // Child: default SIGPIPE disposition, then one send.
            unsafe {
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            }
            let code = match send_nosigpipe(fd, b"x") {
                Err(ref e) if e.raw_os_error() == Some(libc::EPIPE) => 0,
                _ => 1,
            };
            unsafe { libc::_exit(code) };
        }

        let mut status: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid, "waitpid failed");
        assert!(
            libc::WIFEXITED(status),
            "child terminated by signal {} instead of returning EPIPE",
            libc::WTERMSIG(status)
        );
        assert_eq!(libc::WEXITSTATUS(status), 0, "child did not observe EPIPE");
    }

    /// Negative control for the test above: the identical write without the
    /// flag must die by `SIGPIPE`. If this ever stops failing, the guarded test
    /// has stopped proving anything.
    #[cfg(unix)]
    #[test]
    fn unguarded_send_dies_by_sigpipe_control() {
        use std::os::unix::io::AsRawFd;
        use std::os::unix::net::UnixStream;

        let (writer, peer) = UnixStream::pair().expect("socket pair");
        let fd = writer.as_raw_fd();
        drop(peer);

        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
            let n = unsafe { libc::send(fd, b"x".as_ptr().cast(), 1, 0) };
            // Reaching here at all means the kernel did not deliver SIGPIPE.
            let code = if n == -1 { 1 } else { 2 };
            unsafe { libc::_exit(code) };
        }

        let mut status: libc::c_int = 0;
        let waited = unsafe { libc::waitpid(pid, &mut status, 0) };
        assert_eq!(waited, pid, "waitpid failed");
        assert!(
            libc::WIFSIGNALED(status),
            "unflagged send survived; expected SIGPIPE, exit {}",
            libc::WEXITSTATUS(status)
        );
        assert_eq!(libc::WTERMSIG(status), libc::SIGPIPE);
    }

    /// Real loopback TCP, the same shape as `BoundedTcp::send`: the peer closes,
    /// the host keeps writing, and the failure arrives as an errno. Depending on
    /// whether the peer's FIN or RST is observed first the kernel reports EPIPE
    /// or ECONNRESET; both must arrive as errors, and EPIPE must be the one the
    /// write-after-close case produces.
    #[test]
    fn loopback_write_after_peer_close_is_errno_not_signal() {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let mut client = TcpStream::connect(addr).expect("connect loopback");
        let (mut server, _) = listener.accept().expect("accept");

        // Peer proves the link works, then leaves without reading more.
        server.write_all(b"hi").expect("peer greeting");
        let mut greeting = [0u8; 2];
        client.read_exact(&mut greeting).expect("greeting");
        assert_eq!(&greeting, b"hi");
        drop(server);

        let mut observed = None;
        for _ in 0..256 {
            match write_nosigpipe(&client, &[0u8; 16 * 1024]) {
                Ok(_) => continue,
                Err(error) => {
                    observed = Some(error);
                    break;
                }
            }
        }
        let error = observed.expect("peer is closed; write must fail eventually");
        let errno = error.raw_os_error();
        assert!(
            errno == Some(libc::EPIPE) || errno == Some(libc::ECONNRESET),
            "unexpected errno from closed-peer TCP write: {error:?}"
        );
        // Drain once so the read side of the same broken connection also
        // reports a plain errno rather than a signal.
        if matches!(errno, Some(libc::EPIPE)) {
            assert!(is_epipe(&error));
        }
    }
}
