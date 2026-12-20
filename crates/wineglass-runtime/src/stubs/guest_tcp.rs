//! Narrow Darwin TCP ABI for explicit launch integration. This module is
//! not installed by the default registry and cannot expose host handles.

use super::{
    guest_network_trace::{failure, mark},
    stub_handler, GuestMemory, GuestWait, GuestWaitResult, StubArgs, StubOutcome, StubRegistry,
};
use std::{
    collections::HashMap,
    net::{Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, SocketAddrV6},
    sync::{Arc, Mutex},
    time::Instant,
};
use wineglass_host::net::{BoundedTcp, DarwinNetError, TcpFamily, TcpReady, TcpStatus, TCP_IO_MAX};

#[path = "guest_tcp_readiness.rs"]
mod readiness;

const AF_INET: u8 = 2;
const AF_INET6: u8 = 30;
const IPPROTO_TCP: u32 = 6;
const SOCK_STREAM: u32 = 1;
const O_RDWR: u32 = 2;
const O_NONBLOCK: u32 = 4;
const FD_CLOEXEC: u32 = 1;
const SOL_SOCKET: u32 = 0xffff;
const SO_ERROR: u32 = 0x1007;
const SO_TYPE: u32 = 0x1008;
const SO_NOSIGPIPE: u32 = 0x1022;
const TCP_NODELAY: u32 = 1;
// Darwin tuning options curl 7.48 issues best-effort (CURLOPT_TCP_KEEPALIVE,
// buffer sizing). The host stream owns the real values; accept and ignore.
const SO_REUSEADDR: u32 = 0x4;
const SO_KEEPALIVE: u32 = 0x8;
const SO_SNDBUF: u32 = 0x1001;
const SO_RCVBUF: u32 = 0x1002;
const TCP_KEEPALIVE: u32 = 0x10;
const TCP_KEEPINTVL: u32 = 0x101;
const TCP_KEEPCNT: u32 = 0x102;
const MSG_DONTWAIT: u32 = 0x80;

const EBADF: u32 = 9;
const EFAULT: u32 = 14;
const EINVAL: u32 = 22;
const EIO: u32 = 5;
const ENOPROTOOPT: u32 = 42;
const EPROTONOSUPPORT: u32 = 43;
const ESOCKTNOSUPPORT: u32 = 44;
const ENOTSUP: u32 = 45;
const EAFNOSUPPORT: u32 = 47;

type AbiResult = Result<u64, u32>;

trait Transport: Send + 'static {
    fn open(&mut self, family: TcpFamily) -> Result<i32, DarwinNetError>;
    fn connect(&mut self, fd: i32, addr: SocketAddr) -> Result<(), DarwinNetError>;
    fn send(&mut self, fd: i32, bytes: &[u8]) -> Result<usize, DarwinNetError>;
    fn recv(&mut self, fd: i32, bytes: &mut [u8]) -> Result<usize, DarwinNetError>;
    fn set_nodelay(&mut self, fd: i32, value: bool) -> Result<(), DarwinNetError>;
    fn take_error(&mut self, fd: i32) -> Result<Option<DarwinNetError>, DarwinNetError>;
    fn readiness(&mut self, fd: i32, read: bool, write: bool) -> Result<TcpReady, DarwinNetError>;
    fn local_addr(&mut self, fd: i32) -> Result<SocketAddr, DarwinNetError>;
    fn peer_addr(&mut self, fd: i32) -> Result<SocketAddr, DarwinNetError>;
    fn shutdown(&mut self, fd: i32, mode: Shutdown) -> Result<(), DarwinNetError>;
    fn close(&mut self, fd: i32) -> Result<(), DarwinNetError>;
}

impl Transport for BoundedTcp {
    fn open(&mut self, family: TcpFamily) -> Result<i32, DarwinNetError> {
        BoundedTcp::open(self, family)
    }
    fn connect(&mut self, fd: i32, addr: SocketAddr) -> Result<(), DarwinNetError> {
        BoundedTcp::connect(self, fd, addr)
    }
    fn send(&mut self, fd: i32, bytes: &[u8]) -> Result<usize, DarwinNetError> {
        BoundedTcp::send(self, fd, bytes)
    }
    fn recv(&mut self, fd: i32, bytes: &mut [u8]) -> Result<usize, DarwinNetError> {
        BoundedTcp::recv(self, fd, bytes)
    }
    fn set_nodelay(&mut self, fd: i32, value: bool) -> Result<(), DarwinNetError> {
        BoundedTcp::set_nodelay(self, fd, value)
    }
    fn take_error(&mut self, fd: i32) -> Result<Option<DarwinNetError>, DarwinNetError> {
        self.take_socket_error(fd)
    }
    fn peer_addr(&mut self, fd: i32) -> Result<SocketAddr, DarwinNetError> {
        BoundedTcp::peer_addr(self, fd)
    }
    fn local_addr(&mut self, fd: i32) -> Result<SocketAddr, DarwinNetError> {
        BoundedTcp::local_addr(self, fd)
    }
    fn readiness(&mut self, fd: i32, read: bool, write: bool) -> Result<TcpReady, DarwinNetError> {
        BoundedTcp::readiness(self, fd, read, write)
    }
    fn shutdown(&mut self, fd: i32, mode: Shutdown) -> Result<(), DarwinNetError> {
        BoundedTcp::shutdown(self, fd, mode)
    }
    fn close(&mut self, fd: i32) -> Result<(), DarwinNetError> {
        BoundedTcp::close(self, fd)
    }
}

#[derive(Clone, Copy, Default)]
struct Settings {
    generation: u64,
    nonblock: bool,
    cloexec: bool,
    no_sigpipe: bool,
    nodelay: bool,
}

struct GuestSockets<T> {
    transport: T,
    settings: HashMap<i32, Settings>,
    next_generation: u64,
}

#[derive(Clone)]
pub struct GuestTcp(Arc<Mutex<GuestSockets<BoundedTcp>>>);

impl GuestTcp {
    /// This does not claim that a connected socket is currently writable.
    pub fn connect_status(&self, fd: i32) -> Result<TcpStatus, DarwinNetError> {
        self.0.lock().unwrap().transport.connect_status(fd)
    }

    /// Ask the installed host transport for actual zero-wait readiness. This
    /// does not consume SO_ERROR or expose a host socket handle to the guest.
    pub fn readiness(&self, fd: i32, read: bool, write: bool) -> Result<TcpReady, DarwinNetError> {
        self.0.lock().unwrap().transport.readiness(fd, read, write)
    }
}

/// Install an explicitly configured provider instead of the legacy socket
/// handlers. Call before framework FD wrappers, which must chain the prior
/// read/close handlers for any descriptors that they do not own.
pub fn install_guest_tcp(reg: &mut StubRegistry, transport: BoundedTcp) -> GuestTcp {
    GuestTcp(install_transport(reg, transport))
}

fn install_transport<T: Transport>(
    reg: &mut StubRegistry,
    transport: T,
) -> Arc<Mutex<GuestSockets<T>>> {
    let provider = Arc::new(Mutex::new(GuestSockets {
        transport,
        settings: HashMap::new(),
        next_generation: 1,
    }));
    for op in [
        "socket",
        "connect",
        "send",
        "recv",
        "fcntl",
        "setsockopt",
        "getsockopt",
        "shutdown",
        "getpeername",
        "getsockname",
        "select",
        "poll",
    ] {
        let sockets = provider.clone();
        // Non-TCP descriptors (stdio, bundle files, pipes) keep the earlier
        // handler for fd-option calls instead of failing with EBADF.
        let prior_fd_op = if matches!(op, "fcntl" | "setsockopt" | "getsockopt") {
            reg.registered_handler(op)
        } else {
            None
        };
        let handler = stub_handler(move |a, mem, out| {
            if matches!(op, "select" | "poll") {
                return query_readiness(&sockets, op, a, mem);
            }
            if matches!(op, "fcntl" | "setsockopt" | "getsockopt")
                && !BoundedTcp::handles(a.args[0] as i32)
            {
                return match &prior_fd_op {
                    Some(prior) => prior.lock().unwrap()(a, mem, out),
                    None => outcome(Err(EBADF)),
                };
            }
            outcome(sockets.lock().unwrap().call(op, a, mem))
        });
        reg.register(op, handler.clone());
        if matches!(
            op,
            "connect" | "send" | "recv" | "fcntl" | "select" | "poll"
        ) {
            reg.register(&format!("{op}$NOCANCEL"), handler);
        }
    }
    for op in ["read", "write", "close"] {
        let nocancel = format!("{op}$NOCANCEL");
        let prior = reg.registered_handler(op);
        let prior_nocancel = reg.registered_handler(&nocancel).or_else(|| prior.clone());
        for (name, fallback) in [(op, prior), (nocancel.as_str(), prior_nocancel)] {
            let sockets = provider.clone();
            reg.register(
                name,
                stub_handler(move |a, mem, out| {
                    // Test the reserved range rather than the live table. Closed
                    // TCP descriptors must not silently become a stdio/file FD.
                    if BoundedTcp::handles(a.args[0] as i32) {
                        outcome(sockets.lock().unwrap().call(op, a, mem))
                    } else if let Some(handler) = &fallback {
                        handler.lock().unwrap()(a, mem, out)
                    } else {
                        outcome(Err(EBADF))
                    }
                }),
            );
        }
    }
    provider
}

fn query_readiness<T: Transport>(
    sockets: &Arc<Mutex<GuestSockets<T>>>,
    op: &'static str,
    a: &StubArgs,
    mem: &mut GuestMemory,
) -> StubOutcome {
    let started = Instant::now();
    let mut owned = sockets.lock().unwrap();
    let mut generation = HashMap::new();
    let mut probe_error = false;
    let result = readiness::query(op, mem, a.args, false, |fd, read, write| {
        let current = owned.settings.get(&fd).ok_or(EBADF)?.generation;
        if !a.on_main_thread {
            generation.insert(fd, current);
        }
        let status = host(owned.transport.readiness(fd, read, write));
        probe_error |= status == Err(ENOTSUP);
        status
    });
    drop(owned);
    if result != Err(ENOTSUP) || probe_error || a.on_main_thread {
        if result == Err(ENOTSUP) {
            failure(|| format!("{op} returned ENOTSUP to the guest"));
        }
        return outcome(result);
    }
    let snapshot = match readiness::Snapshot::capture(op, mem, a.args) {
        Ok(snapshot) => snapshot,
        Err(error) => return outcome(Err(error)),
    };
    let Some(deadline) = started.checked_add(snapshot.wait) else {
        return outcome(Err(ENOTSUP));
    };
    let args = a.args;
    let sockets = sockets.clone();
    StubOutcome::GuestWait(GuestWait::new(
        deadline,
        snapshot.ranges(),
        move |mem, expired| {
            // The scheduler also pins these ranges to the parked worker's own
            // live stack. Never write into a buffer another thread changed.
            if !snapshot.unchanged(mem) {
                return GuestWaitResult::Errno(EFAULT);
            }
            let mut owned = sockets.lock().unwrap();
            let mut probe_error = false;
            match readiness::query(op, mem, args, expired, |fd, read, write| {
                let current = owned.settings.get(&fd).ok_or(EBADF)?.generation;
                if generation.get(&fd).copied() != Some(current) {
                    return Err(EBADF);
                }
                let status = host(owned.transport.readiness(fd, read, write));
                probe_error |= status == Err(ENOTSUP);
                status
            }) {
                Ok(value) => GuestWaitResult::Return(value),
                Err(ENOTSUP) if !expired && !probe_error => GuestWaitResult::Pending,
                Err(error) => GuestWaitResult::Errno(error),
            }
        },
    ))
}

fn outcome(result: AbiResult) -> StubOutcome {
    match result {
        Ok(value) => StubOutcome::Return(value),
        Err(errno) => StubOutcome::ReturnWithErrno {
            value: u64::MAX,
            errno,
        },
    }
}

fn host<T>(result: Result<T, DarwinNetError>) -> Result<T, u32> {
    result.map_err(|e| e as u32)
}

impl<T: Transport> GuestSockets<T> {
    fn call(&mut self, op: &str, a: &StubArgs, mem: &mut GuestMemory) -> AbiResult {
        let [x, y, z, t, u, ..] = a.args;
        if op == "socket" {
            let family = match x as u32 {
                n if n == AF_INET as u32 => TcpFamily::Ipv4,
                n if n == AF_INET6 as u32 => TcpFamily::Ipv6,
                _ => {
                    failure(|| format!("socket refused family={}", x as u32));
                    return Err(EAFNOSUPPORT);
                }
            };
            if y as u32 != SOCK_STREAM {
                failure(|| format!("socket refused type={} (only SOCK_STREAM)", y as u32));
                return Err(ESOCKTNOSUPPORT);
            }
            if !matches!(z as u32, 0 | IPPROTO_TCP) {
                return Err(EPROTONOSUPPORT);
            }
            let generation = self.next_generation;
            let next_generation = generation.checked_add(1).ok_or(EIO)?;
            let fd = host(self.transport.open(family))?;
            if !BoundedTcp::handles(fd) || self.settings.contains_key(&fd) {
                return Err(EIO);
            }
            mark("tcp socket opened for the guest");
            self.next_generation = next_generation;
            self.settings.insert(
                fd,
                Settings {
                    generation,
                    ..Settings::default()
                },
            );
            return Ok(fd as u64);
        }
        let fd = x as i32;
        let settings = self.settings.get_mut(&fd).ok_or(EBADF)?;
        match op {
            "close" => {
                host(self.transport.close(fd))?;
                self.settings.remove(&fd);
                return Ok(0);
            }
            "fcntl" => {
                let cmd = y as u32;
                return match cmd {
                    1 => Ok(u64::from(settings.cloexec)),
                    3 => Ok(u64::from(
                        O_RDWR | if settings.nonblock { O_NONBLOCK } else { 0 },
                    )),
                    2 | 4 => {
                        // Darwin arm64 stores variadic arguments on the
                        // guest stack, not in the next argument register.
                        let flags = if a.sp == 0 {
                            z
                        } else {
                            mem.read_u64(a.sp).map_err(|_| EFAULT)?
                        } as u32;
                        if cmd == 2 && flags & !FD_CLOEXEC == 0 {
                            settings.cloexec = flags & FD_CLOEXEC != 0;
                        } else if cmd == 4 && flags & !(3 | O_NONBLOCK) == 0 {
                            settings.nonblock = flags & O_NONBLOCK != 0;
                        } else {
                            return Err(EINVAL);
                        }
                        Ok(0)
                    }
                    _ => Err(EINVAL),
                };
            }
            "connect" => {
                if !settings.nonblock {
                    failure(|| "connect refused: socket is blocking".to_string());
                    return Err(ENOTSUP); // no pretending a blocking call connected
                }
                let addr = decode_sockaddr(mem, y, z as u32)?;
                // EINPROGRESS is the normal nonblocking result, not a failure.
                if let Err(error) = self.transport.connect(fd, addr) {
                    let errno = error as u32;
                    if error != DarwinNetError::InProgress {
                        failure(|| format!("connect not pending errno={errno}"));
                    } else {
                        mark("tcp connect pending on the host");
                    }
                    return Err(errno);
                }
            }
            "send" | "recv" | "read" | "write" => {
                let flags = if matches!(op, "send" | "recv") {
                    t as u32
                } else {
                    0
                };
                if flags & !MSG_DONTWAIT != 0 || (!settings.nonblock && flags & MSG_DONTWAIT == 0) {
                    return Err(ENOTSUP);
                }
                let n = io_len(z)?;
                checked_output(mem, y, n)?;
                if matches!(op, "send" | "write") {
                    let bytes = mem.read_bytes(y, n).map_err(|_| EFAULT)?;
                    return match self.transport.send(fd, &bytes) {
                        Ok(sent) => {
                            mark("tcp send accepted guest bytes");
                            Ok(sent as u64)
                        }
                        // A nonblocking write that would block is not a failure.
                        Err(DarwinNetError::WouldBlock) => Err(DarwinNetError::WouldBlock as u32),
                        Err(error) => {
                            let errno = error as u32;
                            failure(|| format!("{op} failed errno={errno} len={n}"));
                            Err(errno)
                        }
                    };
                }
                let mut bytes = vec![0; n];
                let copied = match self.transport.recv(fd, &mut bytes) {
                    Ok(copied) => copied,
                    Err(DarwinNetError::WouldBlock) => {
                        return Err(DarwinNetError::WouldBlock as u32)
                    }
                    Err(error) => {
                        let errno = error as u32;
                        failure(|| format!("{op} failed errno={errno} len={n}"));
                        return Err(errno);
                    }
                };
                if copied == 0 {
                    failure(|| format!("{op} returned 0 bytes (end of stream)"));
                } else {
                    mark("tcp receive delivered bytes to the guest");
                }
                let prefix = bytes.get(..copied).ok_or(EIO)?;
                mem.write_bytes(y, prefix).map_err(|_| EFAULT)?;
                return Ok(copied as u64);
            }
            "shutdown" => {
                let how = match y as u32 {
                    0 => Shutdown::Read,
                    1 => Shutdown::Write,
                    2 => Shutdown::Both,
                    _ => return Err(EINVAL),
                };
                host(self.transport.shutdown(fd, how))?;
            }
            "getpeername" | "getsockname" => {
                let capacity = output_length(mem, z)?;
                let addr = if op == "getpeername" {
                    self.transport.peer_addr(fd)
                } else {
                    self.transport.local_addr(fd)
                };
                let (data, size) = encode_sockaddr(host(addr)?);
                let n = capacity.min(size);
                checked_outputs(mem, y, n, z, 4)?;
                mem.write_bytes(y, &data[..n]).map_err(|_| EFAULT)?;
                mem.write_u32(z, size as u32).map_err(|_| EFAULT)?;
            }
            "setsockopt" => {
                let key = (y as u32, z as u32);
                let tuning = matches!(
                    key,
                    (
                        SOL_SOCKET,
                        SO_KEEPALIVE | SO_REUSEADDR | SO_SNDBUF | SO_RCVBUF
                    ) | (IPPROTO_TCP, TCP_KEEPALIVE | TCP_KEEPINTVL | TCP_KEEPCNT)
                );
                if !tuning
                    && !matches!(key, (IPPROTO_TCP, TCP_NODELAY) | (SOL_SOCKET, SO_NOSIGPIPE))
                {
                    return Err(ENOPROTOOPT);
                }
                if u as u32 != 4 {
                    return Err(EINVAL);
                }
                checked_output(mem, t, 4)?;
                if tuning {
                    mem.read_u32(t).map_err(|_| EFAULT)?;
                    return Ok(0);
                }
                let enabled = mem.read_u32(t).map_err(|_| EFAULT)? != 0;
                match key {
                    (IPPROTO_TCP, TCP_NODELAY) => {
                        host(self.transport.set_nodelay(fd, enabled))?;
                        settings.nodelay = enabled;
                    }
                    // Rust's host stream does not raise guest POSIX signals.
                    // Expose the opt-in only, not a fictitious SIGPIPE mode.
                    _ if enabled => settings.no_sigpipe = true,
                    _ => return Err(ENOTSUP),
                }
            }
            "getsockopt" => {
                let key = (y as u32, z as u32);
                if !matches!(
                    key,
                    (IPPROTO_TCP, TCP_NODELAY) | (SOL_SOCKET, SO_NOSIGPIPE | SO_TYPE | SO_ERROR)
                ) {
                    return Err(ENOPROTOOPT);
                }
                if output_length(mem, u)? < 4 {
                    return Err(EINVAL);
                }
                // Validate both pointers before taking the one-shot SO_ERROR.
                checked_outputs(mem, t, 4, u, 4)?;
                let value = match key {
                    (IPPROTO_TCP, TCP_NODELAY) => u32::from(settings.nodelay),
                    (SOL_SOCKET, SO_NOSIGPIPE) => u32::from(settings.no_sigpipe),
                    (SOL_SOCKET, SO_TYPE) => SOCK_STREAM,
                    _ => host(self.transport.take_error(fd))?.map_or(0, |err| err as u32),
                };
                mem.write_u32(t, value).map_err(|_| EFAULT)?;
                mem.write_u32(u, 4).map_err(|_| EFAULT)?;
            }
            _ => return Err(ENOTSUP),
        }
        Ok(0)
    }
}

fn io_len(request: u64) -> Result<usize, u32> {
    if request > i64::MAX as u64 {
        return Err(EINVAL);
    }
    Ok(request.min(TCP_IO_MAX as u64) as usize)
}

fn checked_output(mem: &GuestMemory, ptr: u64, n: usize) -> Result<(), u32> {
    if n > 0 && (ptr == 0 || !mem.is_mapped(ptr, n as u64)) {
        return Err(EFAULT);
    }
    Ok(())
}

fn checked_outputs(mem: &GuestMemory, a: u64, an: usize, b: u64, bn: usize) -> Result<(), u32> {
    checked_output(mem, a, an)?;
    checked_output(mem, b, bn)?;
    if an != 0 && bn != 0 && a < b + bn as u64 && b < a + an as u64 {
        return Err(EINVAL);
    }
    Ok(())
}

fn output_length(mem: &GuestMemory, ptr: u64) -> Result<usize, u32> {
    checked_output(mem, ptr, 4)?;
    Ok(mem.read_u32(ptr).map_err(|_| EFAULT)? as usize)
}

pub(super) fn decode_sockaddr(mem: &GuestMemory, ptr: u64, len: u32) -> Result<SocketAddr, u32> {
    if !(2..=128).contains(&len) {
        return Err(EINVAL);
    }
    checked_output(mem, ptr, 2)?;
    let hdr = mem.read_bytes(ptr, 2).map_err(|_| EFAULT)?;
    let size = match hdr[1] {
        AF_INET => 16,
        AF_INET6 => 28,
        _ => return Err(EAFNOSUPPORT),
    };
    if len < size || (hdr[0] != 0 && u32::from(hdr[0]) != size) {
        return Err(EINVAL);
    }
    let bytes = mem.read_bytes(ptr, size as usize).map_err(|_| EFAULT)?;
    let port = u16::from_be_bytes([bytes[2], bytes[3]]);
    if size == 16 {
        let ip = Ipv4Addr::from(<[u8; 4]>::try_from(&bytes[4..8]).unwrap());
        Ok(SocketAddr::from((ip, port)))
    } else {
        let flow = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
        let ip = Ipv6Addr::from(<[u8; 16]>::try_from(&bytes[8..24]).unwrap());
        let scope = u32::from_le_bytes(bytes[24..28].try_into().unwrap());
        Ok(SocketAddr::V6(SocketAddrV6::new(ip, port, flow, scope)))
    }
}

pub(super) fn encode_sockaddr(addr: SocketAddr) -> ([u8; 28], usize) {
    let mut b = [0; 28];
    b[2..4].copy_from_slice(&addr.port().to_be_bytes());
    match addr {
        SocketAddr::V4(v4) => {
            b[..2].copy_from_slice(&[16, AF_INET]);
            b[4..8].copy_from_slice(&v4.ip().octets());
            (b, 16)
        }
        SocketAddr::V6(v6) => {
            b[..2].copy_from_slice(&[28, AF_INET6]);
            b[4..8].copy_from_slice(&v6.flowinfo().to_be_bytes());
            b[8..24].copy_from_slice(&v6.ip().octets());
            b[24..28].copy_from_slice(&v6.scope_id().to_le_bytes());
            (b, 28)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Observed {
        endpoint: Option<SocketAddr>,
        family: Option<TcpFamily>,
        data: Vec<u8>,
        nodelay: bool,
        suppress_ready: bool,
        error: Option<DarwinNetError>,
        closed: u32,
    }

    struct Fixture(Arc<Mutex<Observed>>);
    impl Transport for Fixture {
        fn open(&mut self, family: TcpFamily) -> Result<i32, DarwinNetError> {
            self.0.lock().unwrap().family = Some(family);
            Ok(100)
        }
        fn connect(&mut self, _: i32, addr: SocketAddr) -> Result<(), DarwinNetError> {
            self.0.lock().unwrap().endpoint = Some(addr);
            Err(DarwinNetError::InProgress)
        }
        fn send(&mut self, _: i32, bytes: &[u8]) -> Result<usize, DarwinNetError> {
            self.0.lock().unwrap().data.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn recv(&mut self, _: i32, bytes: &mut [u8]) -> Result<usize, DarwinNetError> {
            let n = 3.min(bytes.len());
            bytes[..n].copy_from_slice(&b"yes"[..n]);
            Ok(n)
        }
        fn set_nodelay(&mut self, _: i32, value: bool) -> Result<(), DarwinNetError> {
            self.0.lock().unwrap().nodelay = value;
            Ok(())
        }
        fn take_error(&mut self, _: i32) -> Result<Option<DarwinNetError>, DarwinNetError> {
            Ok(self.0.lock().unwrap().error.take())
        }
        fn peer_addr(&mut self, _: i32) -> Result<SocketAddr, DarwinNetError> {
            self.0
                .lock()
                .unwrap()
                .endpoint
                .ok_or(DarwinNetError::NotConnected)
        }
        fn local_addr(&mut self, _: i32) -> Result<SocketAddr, DarwinNetError> {
            Ok("192.0.2.6:1024".parse().unwrap())
        }
        fn readiness(
            &mut self,
            _: i32,
            read: bool,
            write: bool,
        ) -> Result<TcpReady, DarwinNetError> {
            if self.0.lock().unwrap().suppress_ready {
                return Ok(TcpReady::default());
            }
            Ok(TcpReady {
                readable: read,
                writable: write,
                ..Default::default()
            })
        }
        fn shutdown(&mut self, _: i32, _: Shutdown) -> Result<(), DarwinNetError> {
            Ok(())
        }
        fn close(&mut self, _: i32) -> Result<(), DarwinNetError> {
            self.0.lock().unwrap().closed += 1;
            Ok(())
        }
    }

    fn call(
        reg: &mut StubRegistry,
        mem: &mut GuestMemory,
        name: &str,
        values: &[u64],
    ) -> StubOutcome {
        let mut args = [0; 8];
        args[..values.len()].copy_from_slice(values);
        reg.dispatch(name, args, 0, 0, 0x1010, mem)
            .unwrap_or_else(|| panic!("missing {name}"))
    }

    fn err(errno: u32) -> StubOutcome {
        StubOutcome::ReturnWithErrno {
            value: u64::MAX,
            errno,
        }
    }

    fn setup() -> (StubRegistry, GuestMemory, Arc<Mutex<Observed>>) {
        let record = Arc::new(Mutex::new(Observed::default()));
        let mut reg = StubRegistry::new();
        for n in ["read", "write", "close"] {
            reg.register(n, stub_handler(|_, _, _| StubOutcome::Return(84)));
        }
        install_transport(&mut reg, Fixture(record.clone()));
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        (reg, mem, record)
    }

    #[test]
    fn guest_tcp_uses_darwin_ipv6_and_arm_stack_fcntl() {
        let (mut reg, mut mem, state) = setup();
        assert_eq!(
            call(&mut reg, &mut mem, "_socket", &[30, 1, 6]),
            StubOutcome::Return(100)
        );
        assert!(matches!(
            state.lock().unwrap().family,
            Some(TcpFamily::Ipv6)
        ));
        assert_eq!(
            call(&mut reg, &mut mem, "fcntl", &[100, 3]),
            StubOutcome::Return(2)
        );
        let target: SocketAddr = "[2001:db8:0:1::9]:80".parse().unwrap();
        let mut sockaddr = [0u8; 28];
        sockaddr[..4].copy_from_slice(&[28, 30, 0, 80]);
        sockaddr[8..24].copy_from_slice(
            &"2001:db8:0:1::9"
                .parse::<std::net::Ipv6Addr>()
                .unwrap()
                .octets(),
        );
        mem.write_bytes(0x1080, &sockaddr).unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, "connect", &[100, 0x1080, 28]),
            err(45)
        ); // blocking unsupported
        assert!(state.lock().unwrap().endpoint.is_none());
        mem.write_u64(0x1010, 6).unwrap(); // O_RDWR | O_NONBLOCK; x2 must be ignored.
        assert_eq!(
            call(&mut reg, &mut mem, "fcntl", &[100, 4, u64::MAX]),
            StubOutcome::Return(0)
        );
        assert_eq!(
            call(&mut reg, &mut mem, "fcntl", &[100, 3]),
            StubOutcome::Return(6)
        );
        assert_eq!(
            call(&mut reg, &mut mem, "connect", &[100, 0x1080, 15]),
            err(22)
        );
        assert_eq!(
            call(&mut reg, &mut mem, "connect", &[100, 0x1080, 28]),
            err(36)
        );
        assert_eq!(state.lock().unwrap().endpoint, Some(target));
        mem.write_u32(0x10f0, 8).unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, "getpeername", &[100, 0x1100, 0x10f0]),
            StubOutcome::Return(0)
        );
        assert_eq!(mem.read_u32(0x10f0).unwrap(), 28);
        assert_eq!(mem.read_bytes(0x1100, 8).unwrap(), sockaddr[..8]);
    }

    #[test]
    fn guest_tcp_checks_guest_buffers_and_preserves_owned_close_and_prior_fds() {
        let (mut reg, mut mem, state) = setup();
        for name in ["read$NOCANCEL", "write", "close$NOCANCEL"] {
            assert_eq!(
                call(&mut reg, &mut mem, name, &[1, 0, 9]),
                StubOutcome::Return(84)
            );
        }
        assert_eq!(call(&mut reg, &mut mem, "socket", &[2, 2, 0]), err(44));
        assert_eq!(call(&mut reg, &mut mem, "socket", &[2, 1, 17]), err(43));
        assert_eq!(
            call(&mut reg, &mut mem, "socket", &[2, 1, 0]),
            StubOutcome::Return(100)
        );
        mem.write_u64(0x1010, 4).unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, "fcntl", &[100, 4]),
            StubOutcome::Return(0)
        );
        mem.write_bytes(0x1080, b"hello").unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, "write", &[100, 0x1080, 5]),
            StubOutcome::Return(5)
        );
        assert_eq!(
            call(&mut reg, &mut mem, "send", &[100, 0x1fff, 2, 0]),
            err(14)
        );
        assert_eq!(call(&mut reg, &mut mem, "recv", &[100, 0, 5, 0]), err(14));
        assert_eq!(state.lock().unwrap().data, b"hello");
        mem.write_bytes(0x1090, &[0xa5; 6]).unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, "read$NOCANCEL", &[100, 0x1090, 6]),
            StubOutcome::Return(3)
        );
        assert_eq!(mem.read_bytes(0x1090, 6).unwrap(), b"yes\xa5\xa5\xa5");
        assert_eq!(
            call(&mut reg, &mut mem, "close", &[100]),
            StubOutcome::Return(0)
        );
        for name in ["read", "write$NOCANCEL", "close", "shutdown"] {
            assert_eq!(call(&mut reg, &mut mem, name, &[100, 0, 0]), err(9));
        }
        assert_eq!(state.lock().unwrap().closed, 1);
    }

    #[test]
    fn guest_tcp_installs_owned_poll_and_checked_real_local_endpoint_shape() {
        let (mut reg, mut mem, _) = setup();
        call(&mut reg, &mut mem, "socket", &[2, 1, 0]);
        mem.write_bytes(0x1080, &[100, 0, 0, 0, 5, 0, 0, 0])
            .unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, "poll", &[0x1080, 1, 0]),
            StubOutcome::Return(1)
        );
        assert_eq!(mem.read_bytes(0x1086, 2).unwrap(), [5, 0]);
        mem.write_u32(0x10f0, 16).unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, "getsockname", &[100, 0x1100, 0x10f0]),
            StubOutcome::Return(0)
        );
        assert_eq!(
            mem.read_bytes(0x1100, 8).unwrap(),
            [16, 2, 4, 0, 192, 0, 2, 6]
        );
        call(&mut reg, &mut mem, "close", &[100]);
        assert_eq!(
            call(&mut reg, &mut mem, "poll", &[0x1080, 1, 0]),
            StubOutcome::Return(1)
        );
        assert_eq!(mem.read_bytes(0x1086, 2).unwrap(), [32, 0]);
    }

    #[test]
    fn guest_tcp_accepts_curl_keepalive_and_buffer_tuning() {
        let (mut reg, mut mem, _) = setup();
        call(&mut reg, &mut mem, "socket", &[2, 1, 0]);
        mem.write_u32(0x1080, 1).unwrap();
        for (level, opt) in [(0xffff, 0x8), (0xffff, 0x1002), (6, 0x10), (6, 0x101)] {
            assert_eq!(
                call(
                    &mut reg,
                    &mut mem,
                    "setsockopt",
                    &[100, level, opt, 0x1080, 4]
                ),
                StubOutcome::Return(0)
            );
        }
        assert_eq!(
            call(
                &mut reg,
                &mut mem,
                "setsockopt",
                &[100, 0xffff, 0x8, 0x1080, 2]
            ),
            err(22)
        );
        assert_eq!(
            call(&mut reg, &mut mem, "setsockopt", &[100, 0xffff, 0x8, 0, 4]),
            err(14)
        );
        assert_eq!(
            call(
                &mut reg,
                &mut mem,
                "setsockopt",
                &[100, 0xffff, 0x1234, 0x1080, 4]
            ),
            err(42)
        );
    }

    #[test]
    fn guest_tcp_deferred_poll_never_writes_changed_buffers_or_reused_fds() {
        use super::super::GuestWaitResult;
        let (mut reg, mut mem, observed) = setup();
        call(&mut reg, &mut mem, "socket", &[2, 1, 0]);
        observed.lock().unwrap().suppress_ready = true;
        let original = [100, 0, 0, 0, 1, 0, 0xa5, 0xa5];
        mem.write_bytes(0x1080, &original).unwrap();
        assert_eq!(call(&mut reg, &mut mem, "poll", &[0x1080, 1, 10]), err(45));
        reg.on_main_thread = false;
        let request = |r: &mut StubRegistry, m: &mut GuestMemory| {
            let StubOutcome::GuestWait(wait) = call(r, m, "poll", &[0x1080, 1, 10]) else {
                panic!("no worker wait");
            };
            wait
        };
        let wait = request(&mut reg, &mut mem);
        assert_eq!((wait.poll)(&mut mem, false), GuestWaitResult::Pending);
        mem.write_bytes(0x1086, &[0x63, 0x63]).unwrap();
        assert_eq!((wait.poll)(&mut mem, true), GuestWaitResult::Errno(14));
        assert_eq!(mem.read_bytes(0x1086, 2).unwrap(), [0x63, 0x63]);

        mem.write_bytes(0x1080, &original).unwrap();
        let wait = request(&mut reg, &mut mem);
        assert_eq!((wait.poll)(&mut mem, true), GuestWaitResult::Return(0));
        assert_eq!(mem.read_bytes(0x1086, 2).unwrap(), [0, 0]);

        mem.write_bytes(0x1080, &original).unwrap();
        let wait = request(&mut reg, &mut mem);
        call(&mut reg, &mut mem, "close", &[100]);
        call(&mut reg, &mut mem, "socket", &[2, 1, 0]);
        observed.lock().unwrap().suppress_ready = false;
        assert_eq!((wait.poll)(&mut mem, false), GuestWaitResult::Return(1));
        assert_eq!(mem.read_bytes(0x1086, 2).unwrap(), [32, 0]); // POLLNVAL, not new fd data
    }

    #[test]
    fn guest_tcp_so_error_is_not_consumed_on_a_bad_guest_output() {
        let (mut reg, mut mem, state) = setup();
        call(&mut reg, &mut mem, "socket", &[2, 1, 0]);
        state.lock().unwrap().error = Some(DarwinNetError::ConnectionRefused);
        mem.write_u32(0x10e0, 4).unwrap();
        assert_eq!(
            call(
                &mut reg,
                &mut mem,
                "getsockopt",
                &[100, 0xffff, 0x1007, 0, 0x10e0]
            ),
            err(14)
        );
        assert_eq!(
            state.lock().unwrap().error,
            Some(DarwinNetError::ConnectionRefused)
        );
        assert_eq!(
            call(
                &mut reg,
                &mut mem,
                "getsockopt",
                &[100, 0xffff, 0x1007, 0x1100, 0x10e0]
            ),
            StubOutcome::Return(0)
        );
        assert_eq!(mem.read_u32(0x1100).unwrap(), 61);
        assert_eq!(
            call(
                &mut reg,
                &mut mem,
                "getsockopt",
                &[100, 0xffff, 0x1007, 0x1100, 0x10e0]
            ),
            StubOutcome::Return(0)
        );
        assert_eq!(mem.read_u32(0x1100).unwrap(), 0);
        mem.write_u32(0x1100, 1).unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, "setsockopt", &[100, 6, 1, 0x1100, 4]),
            StubOutcome::Return(0)
        );
        assert!(state.lock().unwrap().nodelay);
        assert_eq!(
            call(&mut reg, &mut mem, "setsockopt", &[100, 6, 2, 0x1100, 4]),
            err(42)
        );
    }
}
