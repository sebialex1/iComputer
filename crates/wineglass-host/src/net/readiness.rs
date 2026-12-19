//! Zero-wait readiness of host-owned TCP streams.
//!
//! The descriptor is borrowed only across the kernel query. No socket is
//! created, no packet is sent, and no pending socket error is consumed.

use std::{io, net::TcpStream};

/// Platform-neutral readiness bits, not an assertion that the next syscall
/// will succeed. EOF, error, and invalid handle remain distinct.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpReady {
    pub readable: bool,
    pub writable: bool,
    pub error: bool,
    pub hangup: bool,
    pub invalid: bool,
}

#[cfg(any(windows, unix))]
#[derive(Clone, Copy)]
struct PollBits {
    read: i16,
    write: i16,
    error: i16,
    hangup: i16,
    invalid: i16,
}

#[cfg(any(windows, unix))]
impl PollBits {
    fn request(self, want_read: bool, want_write: bool) -> i16 {
        let read = if want_read { self.read } else { 0 };
        let write = if want_write { self.write } else { 0 };
        if read | write == 0 {
            // Winsock requires one supported interest. For an error-only
            // query request normal read and mask it back out on return.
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

#[cfg(windows)]
pub(super) fn poll(stream: &TcpStream, want_read: bool, want_write: bool) -> io::Result<TcpReady> {
    use std::os::windows::io::{AsRawSocket, AsSocket};
    use windows::Win32::Networking::WinSock::{
        WSAGetLastError, WSAPoll, POLLERR, POLLHUP, POLLNVAL, POLLRDNORM, POLLWRNORM, SOCKET,
        WSAPOLLFD, WSAPOLL_EVENT_FLAGS,
    };

    let bits = PollBits {
        read: POLLRDNORM.0,
        write: POLLWRNORM.0,
        error: POLLERR.0,
        hangup: POLLHUP.0,
        invalid: POLLNVAL.0,
    };
    let socket = stream.as_socket();
    let mut fd = WSAPOLLFD {
        fd: SOCKET(socket.as_raw_socket() as usize),
        events: WSAPOLL_EVENT_FLAGS(bits.request(want_read, want_write)),
        revents: WSAPOLL_EVENT_FLAGS(0),
    };
    // SAFETY: fd is an initialized one-element array backed by a live borrowed
    // Winsock socket. Zero timeout: never wait for the guest or host network.
    match unsafe { WSAPoll(&mut fd, 1, 0) } {
        0 => Ok(TcpReady::default()),
        1 => Ok(bits.decode(fd.revents.0, want_read, want_write)),
        // SAFETY: Winsock's thread-local error is read immediately on failure.
        _ => Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }.0)),
    }
}

#[cfg(unix)]
pub(super) fn poll(stream: &TcpStream, want_read: bool, want_write: bool) -> io::Result<TcpReady> {
    use std::os::fd::{AsFd, AsRawFd};

    let bits = PollBits {
        read: libc::POLLIN,
        write: libc::POLLOUT,
        error: libc::POLLERR,
        hangup: libc::POLLHUP,
        invalid: libc::POLLNVAL,
    };
    let socket = stream.as_fd();
    let mut fd = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: bits.request(want_read, want_write),
        revents: 0,
    };
    // SAFETY: same bounded one-element query on a live borrowed POSIX socket.
    match unsafe { libc::poll(&mut fd, 1, 0) } {
        0 => Ok(TcpReady::default()),
        1 => Ok(bits.decode(fd.revents, want_read, want_write)),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(not(any(windows, unix)))]
pub(super) fn poll(
    _stream: &TcpStream,
    _want_read: bool,
    _want_write: bool,
) -> io::Result<TcpReady> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

#[cfg(all(test, any(windows, unix)))]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{Shutdown, TcpListener},
        time::{Duration, Instant},
    };

    #[test]
    fn simulated_os_events_never_invent_writability_and_keep_terminal_bits() {
        let bits = PollBits {
            read: 8,
            write: 16,
            error: 1,
            hangup: 2,
            invalid: 4,
        };
        assert_eq!(bits.request(true, true), 24);
        assert_eq!(bits.request(false, true), 16);
        assert_eq!(bits.request(false, false), 8);
        assert_eq!(bits.decode(0, true, true), TcpReady::default());
        let ready = bits.decode(8 | 16 | 1 | 2, false, false);
        assert_eq!(
            ready,
            TcpReady {
                error: true,
                hangup: true,
                ..TcpReady::default()
            }
        );
        let invalid = bits.decode(4 | 8 | 16, true, true);
        assert_eq!(
            invalid,
            TcpReady {
                invalid: true,
                ..TcpReady::default()
            }
        );
    }

    #[test]
    fn owned_loopback_readiness_follows_data_and_eof_without_consuming_bytes() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client =
            TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_secs(2))
                .unwrap();
        listener.set_nonblocking(true).unwrap();
        let accept_deadline = Instant::now() + Duration::from_secs(2);
        let mut peer = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < accept_deadline,
                        "owned peer was not accepted"
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(error) => panic!("owned loopback accept failed: {error}"),
            }
        };
        client.set_nonblocking(true).unwrap();

        let initial = poll(&client, true, true).unwrap();
        assert!(initial.writable);
        assert!(!initial.readable && !initial.hangup && !initial.error && !initial.invalid);
        assert_eq!(poll(&client, false, false).unwrap(), TcpReady::default());

        peer.set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        peer.write_all(b"p").unwrap();
        let wait_for_read = |socket: &TcpStream| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let ready = poll(socket, true, false).unwrap();
                assert!(!ready.writable && !ready.error && !ready.invalid);
                if ready.readable || ready.hangup {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "owned stream did not become readable"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        wait_for_read(&client);
        wait_for_read(&client);
        let mut bytes = [0; 1];
        client.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"p");
        assert!(!poll(&client, true, false).unwrap().readable);

        peer.shutdown(Shutdown::Write).unwrap();
        wait_for_read(&client);
        assert_eq!(client.read(&mut bytes).unwrap(), 0);
        // Incoming EOF is a half-close, so sending in the opposite direction
        // still works; an EOF is not an implicit whole-socket failure.
        assert_eq!(client.write(b"x").unwrap(), 1);
    }
}
