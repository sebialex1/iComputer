//! Host-backed BSD socket options for the guest `getsockopt`/`setsockopt` ABI.
//!
//! Every accepted option is applied to, or read back from, the real host
//! socket. Nothing here caches a guest-side shadow value: `getsockopt` on
//! `TCP_NODELAY` reports what the kernel currently has, and `SO_ERROR` is the
//! kernel's one-shot pending-error slot (`getsockopt` consumes it, so the
//! second read returns 0).
//!
//! Only options with a genuine host effect are supported. Anything else is
//! `ENOPROTOOPT` rather than a silent success, so a guest that depends on an
//! unsupported tuning cannot be lied to.

use std::{io, net::TcpStream};

use crate::net::DarwinNetError;

/// `SOL_SOCKET` in the Darwin/BSD ABI (not the Linux value).
pub const SOL_SOCKET: u32 = 0xffff;
/// `SO_ERROR` in the Darwin/BSD ABI.
pub const SO_ERROR: u32 = 0x1007;
/// `IPPROTO_TCP` level.
pub const IPPROTO_TCP: u32 = 6;
/// `TCP_NODELAY` option number.
pub const TCP_NODELAY: u32 = 1;

const ENOPROTOOPT: u32 = 42;
const EINVAL: u32 = 22;

/// Failure of one guest socket-option call, already in Darwin errno terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SockOptError {
    /// The option has no honest host implementation (`ENOPROTOOPT`).
    NoProtocolOption,
    /// The guest supplied a bad length or value (`EINVAL`).
    InvalidArgument,
    /// The host socket call itself failed.
    Host(DarwinNetError),
}

impl SockOptError {
    /// Darwin errno a guest observes for this failure.
    pub fn errno(self) -> u32 {
        match self {
            Self::NoProtocolOption => ENOPROTOOPT,
            Self::InvalidArgument => EINVAL,
            Self::Host(error) => error as u32,
        }
    }
}

impl From<io::Error> for SockOptError {
    fn from(error: io::Error) -> Self {
        Self::Host(DarwinNetError::from(error))
    }
}

/// `setsockopt` for the options this host actually implements.
///
/// `value` is the guest's option payload; only a 4-byte `int` form is
/// accepted, which is what Darwin's `TCP_NODELAY` takes.
pub fn set_option(
    stream: &TcpStream,
    level: u32,
    name: u32,
    value: &[u8],
) -> Result<(), SockOptError> {
    match (level, name) {
        (IPPROTO_TCP, TCP_NODELAY) => {
            let enabled = int_option(value)? != 0;
            set_nodelay(stream, enabled).map_err(SockOptError::Host)
        }
        // `SO_ERROR` is a read-only pending-error slot on Darwin, so a set is
        // not a silent success.
        (SOL_SOCKET, SO_ERROR) => Err(SockOptError::NoProtocolOption),
        _ => Err(SockOptError::NoProtocolOption),
    }
}

/// `getsockopt` for the options this host actually implements.
///
/// The result is always a 4-byte `int` value, matching the guest ABI.
/// `SO_ERROR` consumes the pending error exactly like the kernel does.
pub fn get_option(stream: &TcpStream, level: u32, name: u32) -> Result<u32, SockOptError> {
    match (level, name) {
        (IPPROTO_TCP, TCP_NODELAY) => Ok(u32::from(nodelay(stream).map_err(SockOptError::Host)?)),
        (SOL_SOCKET, SO_ERROR) => Ok(take_socket_error(stream)
            .map_err(SockOptError::Host)?
            .map_or(0, |error| error as u32)),
        _ => Err(SockOptError::NoProtocolOption),
    }
}

/// Typed `TCP_NODELAY` setter used by the host socket table. This is the real
/// `setsockopt(IPPROTO_TCP, TCP_NODELAY)` on the host descriptor.
pub fn set_nodelay(stream: &TcpStream, enabled: bool) -> Result<(), DarwinNetError> {
    Ok(stream.set_nodelay(enabled)?)
}

/// Typed `TCP_NODELAY` getter that reads the kernel state, not a shadow copy.
pub fn nodelay(stream: &TcpStream) -> Result<bool, DarwinNetError> {
    Ok(stream.nodelay()?)
}

/// Read-and-clear the kernel's pending socket error, exactly as
/// `getsockopt(SOL_SOCKET, SO_ERROR)` does. `None` means "no pending error",
/// which the ABI reports as the number 0; a consumed error is gone from the
/// kernel slot afterwards.
pub fn take_socket_error(stream: &TcpStream) -> Result<Option<DarwinNetError>, DarwinNetError> {
    Ok(stream.take_error()?.map(DarwinNetError::from))
}

fn int_option(value: &[u8]) -> Result<i32, SockOptError> {
    match value {
        [a, b, c, d] => Ok(i32::from_ne_bytes([*a, *b, *c, *d])),
        _ => Err(SockOptError::InvalidArgument),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    /// Kernel value read straight from `getsockopt(2)`, independent of std's
    /// bookkeeping. It takes the *host*'s numeric level/option values, not the
    /// Darwin ABI constants above: the kernel never sees the guest numbers.
    #[cfg(unix)]
    fn raw_int_option(stream: &TcpStream, level: i32, name: i32) -> i32 {
        use std::os::unix::io::AsRawFd;
        let mut value: libc::c_int = -1;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                level,
                name,
                &mut value as *mut _ as *mut libc::c_void,
                &mut len,
            )
        };
        assert_eq!(
            rc,
            0,
            "raw getsockopt failed: {}",
            io::Error::last_os_error()
        );
        value
    }

    fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let client = TcpStream::connect(addr).expect("client connect");
        let (server, _) = listener.accept().expect("accept");
        (client, server)
    }

    #[test]
    fn tcp_nodelay_round_trips_through_the_host_kernel() {
        let (client, _server) = connected_pair();
        // Default is Nagle on.
        assert_eq!(get_option(&client, IPPROTO_TCP, TCP_NODELAY), Ok(0));
        assert_eq!(nodelay(&client), Ok(false));

        set_option(&client, IPPROTO_TCP, TCP_NODELAY, &1i32.to_ne_bytes()).unwrap();
        assert_eq!(get_option(&client, IPPROTO_TCP, TCP_NODELAY), Ok(1));
        assert_eq!(nodelay(&client), Ok(true));
        #[cfg(unix)]
        assert_eq!(
            raw_int_option(&client, libc::IPPROTO_TCP, libc::TCP_NODELAY),
            1
        );

        set_option(&client, IPPROTO_TCP, TCP_NODELAY, &0i32.to_ne_bytes()).unwrap();
        assert_eq!(get_option(&client, IPPROTO_TCP, TCP_NODELAY), Ok(0));
        #[cfg(unix)]
        assert_eq!(
            raw_int_option(&client, libc::IPPROTO_TCP, libc::TCP_NODELAY),
            0
        );

        set_nodelay(&client, true).unwrap();
        assert_eq!(get_option(&client, IPPROTO_TCP, TCP_NODELAY), Ok(1));
    }

    #[test]
    fn so_error_is_zero_and_sticky_zero_on_a_healthy_socket() {
        let (client, _server) = connected_pair();
        assert_eq!(get_option(&client, SOL_SOCKET, SO_ERROR), Ok(0));
        assert_eq!(get_option(&client, SOL_SOCKET, SO_ERROR), Ok(0));
    }

    #[test]
    fn unsupported_options_and_bad_lengths_are_refused() {
        let (client, _server) = connected_pair();
        assert_eq!(
            set_option(&client, SOL_SOCKET, 0x1022, &1i32.to_ne_bytes()),
            Err(SockOptError::NoProtocolOption)
        );
        assert_eq!(
            get_option(&client, SOL_SOCKET, 0x1008),
            Err(SockOptError::NoProtocolOption)
        );
        // SO_ERROR is read-only.
        assert_eq!(
            set_option(&client, SOL_SOCKET, SO_ERROR, &1i32.to_ne_bytes()),
            Err(SockOptError::NoProtocolOption)
        );
        assert_eq!(
            set_option(&client, IPPROTO_TCP, TCP_NODELAY, &[1, 0]),
            Err(SockOptError::InvalidArgument)
        );
        assert_eq!(SockOptError::NoProtocolOption.errno(), 42);
        assert_eq!(SockOptError::InvalidArgument.errno(), 22);
    }

    /// A real refused non-blocking dial leaves `ECONNREFUSED` pending; the
    /// first `getsockopt(SO_ERROR)` must report it and the next must report 0.
    #[cfg(unix)]
    #[test]
    fn so_error_reports_refused_once_then_clears() {
        use std::os::unix::io::FromRawFd;

        // Reserve then release a port so the dial is refused.
        let port = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let client = unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
            assert!(fd >= 0, "socket");
            let flags = libc::fcntl(fd, libc::F_GETFL);
            assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK), 0);
            let mut addr: libc::sockaddr_in = std::mem::zeroed();
            addr.sin_family = libc::AF_INET as libc::sa_family_t;
            addr.sin_port = port.to_be();
            addr.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
            let rc = libc::connect(
                fd,
                &addr as *const _ as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            );
            assert_eq!(rc, -1, "loopback dial should not complete immediately");
            assert_eq!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::EINPROGRESS)
            );
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            assert_eq!(libc::poll(&mut pfd, 1, 2000), 1, "dial did not settle");
            assert_ne!(pfd.revents & (libc::POLLERR | libc::POLLHUP), 0);
            TcpStream::from_raw_fd(fd)
        };
        assert_eq!(
            get_option(&client, SOL_SOCKET, SO_ERROR),
            Ok(DarwinNetError::ConnectionRefused as u32)
        );
        // The kernel slot is already cleared, so our read consumed real state
        // rather than returning a cached copy.
        assert_eq!(raw_int_option(&client, libc::SOL_SOCKET, libc::SO_ERROR), 0);
        assert_eq!(get_option(&client, SOL_SOCKET, SO_ERROR), Ok(0));
    }
}
