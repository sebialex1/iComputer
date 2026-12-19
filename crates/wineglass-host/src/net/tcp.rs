//! Outbound TCP handles for a guest. Host sockets never cross the ABI.
//!
//! Address classification alone is not the route policy. Public dials need
//! an explicit, trusted host route predicate as well as a public-unicast
//! destination. A launch without the route predicate has no TCP egress.

use std::{
    io::{self, Read, Write},
    net::{IpAddr, Shutdown, SocketAddr, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, TryRecvError},
        Arc,
    },
    time::Duration,
};

const FIRST_FD: i32 = 100;
const FD_COUNT: usize = 32;
const MAX_PENDING_DIALS: usize = 8;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const TCP_IO_MAX: usize = 64 * 1024;

/// Darwin error values, independent of host operating system or C runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum DarwinNetError {
    Interrupted = 4,
    Io = 5,
    BadFd = 9,
    PermissionDenied = 13,
    InvalidArgument = 22,
    TooManyFiles = 24,
    BrokenPipe = 32,
    WouldBlock = 35,
    InProgress = 36,
    Already = 37,
    NotSupported = 45,
    FamilyNotSupported = 47,
    AddressInUse = 48,
    AddressNotAvailable = 49,
    NetworkDown = 50,
    NetworkUnreachable = 51,
    ConnectionAborted = 53,
    ConnectionReset = 54,
    NoBuffers = 55,
    IsConnected = 56,
    NotConnected = 57,
    TimedOut = 60,
    ConnectionRefused = 61,
    HostUnreachable = 65,
}

impl From<io::Error> for DarwinNetError {
    fn from(error: io::Error) -> Self {
        use io::ErrorKind as K;
        match error.kind() {
            K::Interrupted => Self::Interrupted,
            K::PermissionDenied => Self::PermissionDenied,
            K::InvalidInput | K::InvalidData => Self::InvalidArgument,
            K::BrokenPipe => Self::BrokenPipe,
            K::WouldBlock => Self::WouldBlock,
            K::Unsupported => Self::NotSupported,
            K::AddrInUse => Self::AddressInUse,
            K::AddrNotAvailable => Self::AddressNotAvailable,
            K::NetworkDown => Self::NetworkDown,
            K::NetworkUnreachable => Self::NetworkUnreachable,
            K::ConnectionAborted => Self::ConnectionAborted,
            K::ConnectionReset => Self::ConnectionReset,
            K::OutOfMemory => Self::NoBuffers,
            K::NotConnected => Self::NotConnected,
            K::TimedOut => Self::TimedOut,
            K::ConnectionRefused => Self::ConnectionRefused,
            K::HostUnreachable => Self::HostUnreachable,
            _ => Self::Io,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub enum TcpAccess {
    #[default]
    Offline,
    PublicOnly,
    // This exception cannot be built into production or broadened to any
    // other port on the loopback interface.
    #[cfg(test)]
    OwnedLoopback(SocketAddr),
}

impl TcpAccess {
    /// Address-only precheck, reusable by DNS/HTTP host adapters. It does
    /// not authorize a dial without the trusted route check.
    pub fn check_target(self, addr: SocketAddr) -> Result<(), DarwinNetError> {
        match self {
            Self::Offline => return Err(DarwinNetError::NetworkDown),
            #[cfg(test)]
            Self::OwnedLoopback(listener) => {
                return if listener == addr && addr.port() != 0 && addr.ip().is_loopback() {
                    Ok(())
                } else {
                    Err(DarwinNetError::PermissionDenied)
                };
            }
            Self::PublicOnly => {}
        }
        let public = match addr {
            SocketAddr::V6(v6) if v6.scope_id() != 0 || v6.flowinfo() != 0 => false,
            _ => is_public_unicast(addr.ip()),
        };
        if public && addr.port() != 0 {
            Ok(())
        } else {
            Err(DarwinNetError::PermissionDenied)
        }
    }
}

fn is_public_unicast(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => !matches!(
            v4.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(v6) => {
            let [a, b, ..] = v6.segments();
            // Require ordinary global unicast rather than mapped IPv4,
            // NAT64, ULA, link-local, multicast, or transition scopes.
            (a & 0xe000 == 0x2000)
                && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
                && a != 0x2002
                && !(a == 0x3fff && b < 0x1000)
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum TcpFamily {
    Ipv4,
    Ipv6,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpStatus {
    Idle,
    Connecting,
    Connected,
    Failed(DarwinNetError),
}

enum State {
    Idle,
    Connecting(PendingConnection),
    Connected(TcpStream),
    Failed {
        error: DarwinNetError,
        error_pending: bool,
    },
}

struct PendingConnection {
    rx: Receiver<Result<TcpStream, DarwinNetError>>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for PendingConnection {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

struct Entry {
    family: TcpFamily,
    state: State,
    nodelay: bool,
}

impl Entry {
    fn refresh(&mut self) {
        let State::Connecting(pending) = &self.state else {
            return;
        };
        let result = match pending.rx.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(DarwinNetError::Io),
        };
        self.state = match result.and_then(|stream| {
            if self.nodelay {
                stream.set_nodelay(true)?;
            }
            Ok(stream)
        }) {
            Ok(stream) => State::Connected(stream),
            Err(error) => State::Failed {
                error,
                error_pending: true,
            },
        };
    }

    fn stream(&mut self) -> Result<&mut TcpStream, DarwinNetError> {
        self.refresh();
        match &mut self.state {
            State::Connected(stream) => Ok(stream),
            State::Connecting(_) => Err(DarwinNetError::WouldBlock),
            State::Failed { error, .. } => Err(*error),
            State::Idle => Err(DarwinNetError::NotConnected),
        }
    }
}

struct PendingDial(Arc<AtomicUsize>);
impl PendingDial {
    fn acquire(count: &Arc<AtomicUsize>) -> Result<Self, DarwinNetError> {
        let mut current = count.load(Ordering::Relaxed);
        loop {
            if current >= MAX_PENDING_DIALS {
                return Err(DarwinNetError::NoBuffers);
            }
            match count.compare_exchange_weak(
                current,
                current + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(Self(count.clone())),
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for PendingDial {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

type RouteCheck = Arc<dyn Fn(SocketAddr) -> bool + Send + Sync>;

/// A launch-scoped, bounded outbound TCP table. It has no listen/bind/raw
/// socket API. A closed FD never affects an in-progress dial's job budget.
pub struct BoundedTcp {
    access: TcpAccess,
    route_check: Option<RouteCheck>,
    entries: [Option<Entry>; FD_COUNT],
    pending: Arc<AtomicUsize>,
}

impl BoundedTcp {
    pub fn new(access: TcpAccess) -> Self {
        Self {
            access,
            route_check: None,
            entries: std::array::from_fn(|_| None),
            pending: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// The launcher supplies a trusted, fast local route inspection only
    /// (not a packet probe). It must reject on-link and host-self routes and
    /// return false for errors/uncertainty. A guest cannot install this gate.
    pub fn with_route_check(
        access: TcpAccess,
        positive_route: impl Fn(SocketAddr) -> bool + Send + Sync + 'static,
    ) -> Self {
        let mut table = Self::new(access);
        table.route_check = Some(Arc::new(positive_route));
        table
    }

    fn slot(fd: i32) -> Option<usize> {
        let index = fd.checked_sub(FIRST_FD)?;
        (0..FD_COUNT as i32)
            .contains(&index)
            .then_some(index as usize)
    }

    /// Dispatch ownership applies even to closed slots, which return EBADF
    /// rather than falling through to an unrelated descriptor namespace.
    pub fn handles(fd: i32) -> bool {
        Self::slot(fd).is_some()
    }

    fn entry_mut(&mut self, fd: i32) -> Result<&mut Entry, DarwinNetError> {
        Self::slot(fd)
            .and_then(|i| self.entries[i].as_mut())
            .ok_or(DarwinNetError::BadFd)
    }

    pub fn open(&mut self, family: TcpFamily) -> Result<i32, DarwinNetError> {
        let Some((i, entry)) = self
            .entries
            .iter_mut()
            .enumerate()
            .find(|(_, e)| e.is_none())
        else {
            return Err(DarwinNetError::TooManyFiles);
        };
        *entry = Some(Entry {
            family,
            state: State::Idle,
            nodelay: false,
        });
        Ok(FIRST_FD + i as i32)
    }

    /// Submit one numeric TCP connect operation. EINPROGRESS means the
    /// worker owns a real dial with a deadline, not that it has connected.
    pub fn connect(&mut self, fd: i32, addr: SocketAddr) -> Result<(), DarwinNetError> {
        {
            let entry = self.entry_mut(fd)?;
            entry.refresh();
            match entry.state {
                State::Connecting(_) => return Err(DarwinNetError::Already),
                State::Connected(_) => return Err(DarwinNetError::IsConnected),
                State::Failed { error, .. } => return Err(error),
                State::Idle => {}
            }
            if !matches!(
                (entry.family, addr),
                (TcpFamily::Ipv4, SocketAddr::V4(_)) | (TcpFamily::Ipv6, SocketAddr::V6(_))
            ) {
                return Err(DarwinNetError::FamilyNotSupported);
            }
        }
        self.access.check_target(addr)?;
        if matches!(self.access, TcpAccess::PublicOnly)
            && !self.route_check.as_ref().is_some_and(|check| check(addr))
        {
            return Err(DarwinNetError::PermissionDenied);
        }
        let permit = PendingDial::acquire(&self.pending)?;
        let (tx, rx) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        let check_cancel = cancelled.clone();
        let access = self.access;
        let route_check = self.route_check.clone();
        std::thread::Builder::new()
            .name("wineglass-tcp".into())
            .spawn(move || {
                // Moving this permit into the worker keeps connect/close loops
                // from exceeding the cap while earlier host operations finish.
                let _permit = permit;
                if check_cancel.load(Ordering::Acquire) {
                    return;
                }
                // A background job may not start immediately: recheck the
                // trusted route as close to socket creation as possible.
                if matches!(access, TcpAccess::PublicOnly)
                    && !route_check.as_ref().is_some_and(|check| check(addr))
                {
                    let _ = tx.send(Err(DarwinNetError::PermissionDenied));
                    return;
                }
                if check_cancel.load(Ordering::Acquire) {
                    return;
                }
                let result =
                    TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT).and_then(|stream| {
                        stream.set_nonblocking(true)?;
                        Ok(stream)
                    });
                let _ = tx.send(result.map_err(DarwinNetError::from));
            })
            .map_err(DarwinNetError::from)?;
        self.entry_mut(fd)?.state = State::Connecting(PendingConnection { rx, cancelled });
        Err(DarwinNetError::InProgress)
    }

    pub fn connect_status(&mut self, fd: i32) -> Result<TcpStatus, DarwinNetError> {
        let entry = self.entry_mut(fd)?;
        entry.refresh();
        Ok(match entry.state {
            State::Idle => TcpStatus::Idle,
            State::Connecting(_) => TcpStatus::Connecting,
            State::Connected(_) => TcpStatus::Connected,
            State::Failed { error, .. } => TcpStatus::Failed(error),
        })
    }

    /// Zero-wait snapshot for a guest-owned slot. Does not consume SO_ERROR.
    pub fn readiness(
        &mut self,
        fd: i32,
        want_read: bool,
        want_write: bool,
    ) -> Result<super::TcpReady, DarwinNetError> {
        let entry = self.entry_mut(fd)?;
        entry.refresh();
        Ok(match &entry.state {
            State::Connected(stream) => super::readiness::poll(stream, want_read, want_write)?,
            State::Idle | State::Connecting(_) => super::TcpReady::default(),
            State::Failed { .. } => super::TcpReady {
                error: true,
                ..Default::default()
            },
        })
    }

    pub fn take_socket_error(&mut self, fd: i32) -> Result<Option<DarwinNetError>, DarwinNetError> {
        let entry = self.entry_mut(fd)?;
        entry.refresh();
        Ok(match &mut entry.state {
            State::Failed {
                error,
                error_pending,
            } if *error_pending => {
                *error_pending = false;
                Some(*error)
            }
            State::Connected(stream) => stream.take_error()?.map(DarwinNetError::from),
            _ => None,
        })
    }

    pub fn send(&mut self, fd: i32, src: &[u8]) -> Result<usize, DarwinNetError> {
        let stream = self.entry_mut(fd)?.stream()?;
        Ok(stream.write(&src[..src.len().min(TCP_IO_MAX)])?)
    }

    pub fn recv(&mut self, fd: i32, dst: &mut [u8]) -> Result<usize, DarwinNetError> {
        let stream = self.entry_mut(fd)?.stream()?;
        let n = dst.len().min(TCP_IO_MAX);
        Ok(stream.read(&mut dst[..n])?)
    }

    pub fn set_nodelay(&mut self, fd: i32, value: bool) -> Result<(), DarwinNetError> {
        let entry = self.entry_mut(fd)?;
        entry.refresh();
        if let State::Connected(stream) = &entry.state {
            stream.set_nodelay(value)?;
        }
        entry.nodelay = value;
        Ok(())
    }

    pub fn peer_addr(&mut self, fd: i32) -> Result<SocketAddr, DarwinNetError> {
        Ok(self.entry_mut(fd)?.stream()?.peer_addr()?)
    }

    /// The actual local endpoint of an established, owned connection.
    /// No interface enumeration or synthetic pre-connect address.
    pub fn local_addr(&mut self, fd: i32) -> Result<SocketAddr, DarwinNetError> {
        Ok(self.entry_mut(fd)?.stream()?.local_addr()?)
    }

    pub fn shutdown(&mut self, fd: i32, mode: Shutdown) -> Result<(), DarwinNetError> {
        Ok(self.entry_mut(fd)?.stream()?.shutdown(mode)?)
    }

    pub fn close(&mut self, fd: i32) -> Result<(), DarwinNetError> {
        Self::slot(fd)
            .and_then(|i| self.entries[i].take())
            .map(|_| ())
            .ok_or(DarwinNetError::BadFd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    const PUBLIC: &str = "93.184.216.34:443"; // only a policy input; must never dial it

    #[test]
    fn offline_or_unverified_routes_never_dial_and_closed_fds_are_rejected() {
        let target = PUBLIC.parse().unwrap();
        let mut offline = BoundedTcp::new(TcpAccess::Offline);
        assert_eq!(offline.connect(-1, target), Err(DarwinNetError::BadFd));
        let fd = offline.open(TcpFamily::Ipv4).unwrap();
        assert_eq!(
            offline.connect(fd, target),
            Err(DarwinNetError::NetworkDown)
        );
        assert_eq!(offline.connect_status(fd), Ok(TcpStatus::Idle));
        offline.close(fd).unwrap();
        assert_eq!(offline.close(fd), Err(DarwinNetError::BadFd));

        let mut route_unknown = BoundedTcp::new(TcpAccess::PublicOnly);
        let fd = route_unknown.open(TcpFamily::Ipv4).unwrap();
        assert_eq!(
            route_unknown.connect(fd, target),
            Err(DarwinNetError::PermissionDenied)
        );

        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probe_count = count.clone();
        let mut direct = BoundedTcp::with_route_check(TcpAccess::PublicOnly, move |candidate| {
            assert_eq!(candidate, target);
            probe_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            false
        });
        let fd = direct.open(TcpFamily::Ipv4).unwrap();
        assert_eq!(
            direct.connect(fd, "127.0.0.1:1".parse().unwrap()),
            Err(DarwinNetError::PermissionDenied)
        );
        assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert_eq!(
            direct.connect(fd, target),
            Err(DarwinNetError::PermissionDenied)
        );
        assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn rejects_special_addresses_and_bounds_guest_socket_namespace() {
        for input in [
            "0.0.0.0:1",
            "127.0.0.1:1",
            "10.1.1.1:1",
            "100.72.0.1:1",
            "172.20.1.1:1",
            "169.254.5.4:1",
            "192.168.3.4:1",
            "192.0.2.1:1",
            "198.18.0.1:1",
            "198.51.100.1:1",
            "203.0.113.1:1",
            "224.1.1.1:1",
            "240.0.0.1:1",
            "[::]:1",
            "[::1]:1",
            "[::ffff:8.8.8.8]:1",
            "[fc00::1]:1",
            "[fe80::1%1]:1",
            "[ff02::1]:1",
            "[64:ff9b::a00:1]:1",
            "[2001:db8::1]:1",
            "[2002:a00:1::1]:1",
            "[3fff::1]:1",
        ] {
            assert_eq!(
                TcpAccess::PublicOnly.check_target(input.parse().unwrap()),
                Err(DarwinNetError::PermissionDenied),
                "{input}"
            );
        }
        assert_eq!(
            TcpAccess::PublicOnly.check_target(PUBLIC.parse().unwrap()),
            Ok(())
        );
        assert_eq!(
            TcpAccess::PublicOnly.check_target("[2606:4700::1111]:443".parse().unwrap()),
            Ok(())
        );
        let mut sockets = BoundedTcp::new(TcpAccess::Offline);
        let ids = (0..32)
            .map(|_| sockets.open(TcpFamily::Ipv6).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, (100..132).collect::<Vec<_>>());
        assert_eq!(
            sockets.open(TcpFamily::Ipv4),
            Err(DarwinNetError::TooManyFiles)
        );
        sockets.close(ids[4]).unwrap();
        assert_eq!(sockets.open(TcpFamily::Ipv4), Ok(ids[4]));
    }

    #[test]
    fn pending_budget_cancellation_and_socket_error_are_bounded() {
        let pending = Arc::new(AtomicUsize::new(0));
        let mut permits: Vec<_> = (0..MAX_PENDING_DIALS)
            .map(|_| PendingDial::acquire(&pending).unwrap())
            .collect();
        assert!(matches!(
            PendingDial::acquire(&pending),
            Err(DarwinNetError::NoBuffers)
        ));
        drop(permits.pop());
        assert!(PendingDial::acquire(&pending).is_ok());

        let mut sockets = BoundedTcp::new(TcpAccess::Offline);
        let fd = sockets.open(TcpFamily::Ipv4).unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        sockets.entry_mut(fd).unwrap().state = State::Connecting(PendingConnection {
            rx,
            cancelled: cancelled.clone(),
        });
        assert_eq!(sockets.connect_status(fd), Ok(TcpStatus::Connecting));
        assert_eq!(
            sockets.readiness(fd, true, true),
            Ok(super::super::TcpReady::default())
        );
        tx.send(Err(DarwinNetError::ConnectionRefused)).unwrap();
        assert_eq!(
            sockets.readiness(fd, true, true),
            Ok(super::super::TcpReady {
                error: true,
                ..Default::default()
            })
        );
        assert_eq!(
            sockets.connect_status(fd),
            Ok(TcpStatus::Failed(DarwinNetError::ConnectionRefused))
        );
        assert_eq!(
            sockets.take_socket_error(fd),
            Ok(Some(DarwinNetError::ConnectionRefused))
        );
        assert_eq!(sockets.take_socket_error(fd), Ok(None));

        let (tx, rx) = mpsc::sync_channel(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        sockets.entry_mut(fd).unwrap().state = State::Connecting(PendingConnection {
            rx,
            cancelled: cancelled.clone(),
        });
        sockets.close(fd).unwrap();
        assert!(cancelled.load(Ordering::Acquire));
        assert!(tx.send(Err(DarwinNetError::ConnectionRefused)).is_err());
    }

    fn round_trip(family: TcpFamily, listen: &str) {
        let listener = TcpListener::bind(listen).unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut tcp = BoundedTcp::new(TcpAccess::OwnedLoopback(addr));
        let fd = tcp.open(family).unwrap();
        assert_eq!(tcp.send(fd, b"x"), Err(DarwinNetError::NotConnected));
        tcp.set_nodelay(fd, true).unwrap();
        assert_eq!(tcp.connect(fd, addr), Err(DarwinNetError::InProgress));
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut peer = loop {
            let status = tcp.connect_status(fd).unwrap();
            assert!(
                matches!(status, TcpStatus::Connecting | TcpStatus::Connected),
                "{status:?}"
            );
            if status == TcpStatus::Connected {
                if let Ok((peer, _)) = listener.accept() {
                    break peer;
                }
            }
            assert!(
                Instant::now() < deadline,
                "owned loopback connection did not finish"
            );
            std::thread::sleep(Duration::from_millis(1));
        };
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        peer.set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(tcp.take_socket_error(fd), Ok(None));
        let ready = tcp.readiness(fd, true, true).unwrap();
        assert!(ready.writable && !ready.readable && !ready.error && !ready.invalid);
        assert_eq!(tcp.peer_addr(fd), Ok(addr));
        assert_eq!(
            tcp.local_addr(fd),
            peer.peer_addr().map_err(DarwinNetError::from)
        );
        assert_eq!(tcp.connect(fd, addr), Err(DarwinNetError::IsConnected));
        let mut buf = [0; 4];
        assert_eq!(tcp.recv(fd, &mut buf), Err(DarwinNetError::WouldBlock));
        assert_eq!(tcp.send(fd, b"ping"), Ok(4));
        peer.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ping");
        peer.write_all(b"pong").unwrap();
        peer.shutdown(Shutdown::Write).unwrap();
        let mut received = Vec::new();
        loop {
            match tcp.recv(fd, &mut buf) {
                Ok(0) => break,
                Ok(n) => received.extend_from_slice(&buf[..n]),
                Err(DarwinNetError::WouldBlock) => std::thread::sleep(Duration::from_millis(1)),
                Err(e) => panic!("read failed: {e:?}"),
            }
            assert!(
                Instant::now() < deadline,
                "owned loopback fixtures unexpectedly waited"
            );
        }
        assert_eq!(received, b"pong");
        tcp.shutdown(fd, Shutdown::Write).unwrap();
        tcp.close(fd).unwrap();
        assert_eq!(tcp.readiness(fd, true, true), Err(DarwinNetError::BadFd));
    }

    #[test]
    fn real_ipv4_traffic_is_process_owned_bounded_and_nonblocking() {
        round_trip(TcpFamily::Ipv4, "127.0.0.1:0");
    }

    #[test]
    fn real_ipv6_traffic_is_process_owned_bounded_and_nonblocking() {
        round_trip(TcpFamily::Ipv6, "[::1]:0");
    }
}
