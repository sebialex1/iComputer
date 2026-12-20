//! Immediate Darwin select/poll snapshots of the owned TCP registry.
//! A deferred query may complete only at real readiness or its worker deadline.

use std::time::Duration;

use super::{
    checked_output, checked_outputs, AbiResult, GuestMemory, TcpReady, EBADF, EFAULT, EINVAL,
    ENOTSUP,
};

const FD_SETSIZE: usize = 1024;
const FD_BYTES: usize = FD_SETSIZE / 8;
const POLL_LIMIT: usize = 256;
const POLLFD_BYTES: usize = 8;
const POLLIN: u16 = 0x0001;
const POLLOUT: u16 = 0x0004;
const POLLERR: u16 = 0x0008;
const POLLHUP: u16 = 0x0010;
const POLLNVAL: u16 = 0x0020;
const POLLRDNORM: u16 = 0x0040;
const POLL_READ: u16 = POLLIN | POLLRDNORM;
const POLLPRI: u16 = 0x0002;
const POLLRDBAND: u16 = 0x0080;
const POLLWRBAND: u16 = 0x0100;
// Priority/band readiness never fires on a TCP stream here, but curl asks for it.
const POLL_NEVER: u16 = POLLPRI | POLLRDBAND | POLLWRBAND;
const POLL_TERMINAL: u16 = POLLERR | POLLHUP | POLLNVAL;

fn timeval_duration(mem: &GuestMemory, ptr: u64) -> Result<Option<Duration>, u32> {
    if ptr == 0 {
        return Ok(None); // NULL requests indefinite wait
    }
    checked_output(mem, ptr, 16)?;
    let seconds = mem.read_u64(ptr).map_err(|_| EFAULT)? as i64;
    let micros = mem.read_u32(ptr + 8).map_err(|_| EFAULT)? as i32;
    if seconds < 0 || !(0..1_000_000).contains(&micros) {
        return Err(EINVAL);
    }
    Ok(Some(Duration::new(seconds as u64, micros as u32 * 1000)))
}

fn fd_set(mem: &GuestMemory, ptr: u64) -> Result<[u8; FD_BYTES], u32> {
    if ptr == 0 {
        return Ok([0; FD_BYTES]);
    }
    checked_output(mem, ptr, FD_BYTES)?;
    Ok(mem
        .read_bytes(ptr, FD_BYTES)
        .map_err(|_| EFAULT)?
        .try_into()
        .unwrap())
}

fn bit(set: &[u8; FD_BYTES], fd: usize) -> bool {
    set[fd / 8] & (1 << (fd % 8)) != 0
}

fn select_at(
    mem: &mut GuestMemory,
    [nfds, rfds, wfds, efds, timeval, ..]: [u64; 8],
    expired: bool,
    mut probe: impl FnMut(i32, bool, bool) -> Result<TcpReady, u32>,
) -> AbiResult {
    let count = usize::try_from(nfds as i32)
        .ok()
        .filter(|n| *n <= FD_SETSIZE)
        .ok_or(EINVAL)?;
    let no_wait = expired || timeval_duration(mem, timeval)? == Some(Duration::ZERO);
    let fds = [rfds, wfds, efds];
    let input = [fd_set(mem, rfds)?, fd_set(mem, wfds)?, fd_set(mem, efds)?];
    // Distinct writeback regions; no partially overwritten aliased sets.
    for i in 0..3 {
        if fds[i] != 0 && timeval != 0 {
            checked_outputs(mem, fds[i], FD_BYTES, timeval, 16)?;
        }
        for j in i + 1..3 {
            if fds[i] != 0 && fds[j] != 0 {
                checked_outputs(mem, fds[i], FD_BYTES, fds[j], FD_BYTES)?;
            }
        }
    }
    if (0..count).any(|fd| bit(&input[2], fd)) {
        return Err(ENOTSUP); // host does not implement urgent/OOB readiness
    }
    let mut output = [[0u8; FD_BYTES]; 3];
    let mut ready_count = 0;
    for fd in 0..count {
        let read = bit(&input[0], fd);
        let write = bit(&input[1], fd);
        if !read && !write {
            continue;
        }
        let ready = probe(fd as i32, read, write)?;
        if ready.invalid {
            return Err(EBADF);
        }
        // EOF wakes readers. A failed connect wakes the writer so SO_ERROR
        // can report the real failure; this never marks the socket connected.
        if read && (ready.readable || ready.hangup || ready.error) {
            output[0][fd / 8] |= 1 << (fd % 8);
            ready_count += 1;
        }
        if write && (ready.writable || ready.error) {
            output[1][fd / 8] |= 1 << (fd % 8);
            ready_count += 1;
        }
    }
    if ready_count == 0 && !no_wait {
        return Err(ENOTSUP);
    }
    for (ptr, data) in fds.into_iter().zip(output) {
        if ptr != 0 {
            mem.write_bytes(ptr, &data).map_err(|_| EFAULT)?;
        }
    }
    Ok(ready_count)
}

fn poll_at(
    mem: &mut GuestMemory,
    [ptr, nfds, timeout, ..]: [u64; 8],
    expired: bool,
    mut probe: impl FnMut(i32, bool, bool) -> Result<TcpReady, u32>,
) -> AbiResult {
    let count = nfds as u32 as usize;
    if count > POLL_LIMIT {
        return Err(EINVAL);
    }
    let byte_len = count * POLLFD_BYTES;
    checked_output(mem, ptr, byte_len)?;
    let input = mem.read_bytes(ptr, byte_len).map_err(|_| EFAULT)?;
    let mut results = Vec::with_capacity(count);
    let mut ready_count = 0;
    for item in input.chunks_exact(POLLFD_BYTES) {
        let fd = i32::from_le_bytes(item[..4].try_into().unwrap());
        let events = u16::from_le_bytes(item[4..6].try_into().unwrap());
        let mut revents = 0;
        if fd >= 0 {
            if events & !(POLL_READ | POLLOUT | POLL_TERMINAL | POLL_NEVER) != 0 {
                return Err(ENOTSUP);
            }
            match probe(fd, events & POLL_READ != 0, events & POLLOUT != 0) {
                Err(EBADF) => revents = POLLNVAL,
                Err(error) => return Err(error),
                Ok(ready) if ready.invalid => revents = POLLNVAL,
                Ok(ready) => {
                    if ready.readable {
                        revents |= events & POLL_READ;
                    }
                    if ready.writable {
                        revents |= events & POLLOUT;
                    }
                    if ready.error {
                        revents |= POLLERR;
                    }
                    if ready.hangup {
                        revents |= POLLHUP;
                    }
                }
            }
        }
        ready_count += u64::from(revents != 0);
        results.push(revents);
    }
    if ready_count == 0 && !expired && timeout as i32 != 0 {
        return Err(ENOTSUP);
    }
    for (i, revents) in results.into_iter().enumerate() {
        mem.write_bytes(ptr + (i * POLLFD_BYTES + 6) as u64, &revents.to_le_bytes())
            .map_err(|_| EFAULT)?;
    }
    Ok(ready_count)
}

pub(super) fn query(
    op: &str,
    mem: &mut GuestMemory,
    args: [u64; 8],
    expired: bool,
    probe: impl FnMut(i32, bool, bool) -> Result<TcpReady, u32>,
) -> AbiResult {
    if op == "select" {
        select_at(mem, args, expired, probe)
    } else {
        poll_at(mem, args, expired, probe)
    }
}

pub(super) struct Snapshot {
    inputs: Vec<(u64, Vec<u8>)>,
    pub(super) wait: Duration,
}

impl Snapshot {
    /// Called only after an immediate supported query found no readiness.
    /// Unsupported interests and indefinite/long waits cannot be deferred.
    pub(super) fn capture(op: &str, mem: &GuestMemory, args: [u64; 8]) -> Result<Self, u32> {
        let mut inputs = Vec::new();
        let mut keep = |ptr, size| {
            checked_output(mem, ptr, size)?;
            let bytes = mem.read_bytes(ptr, size).map_err(|_| EFAULT)?;
            if size != 0 {
                inputs.push((ptr, bytes));
            }
            Ok::<(), u32>(())
        };
        let wait = if op == "select" {
            let count = usize::try_from(args[0] as i32)
                .ok()
                .filter(|n| *n <= FD_SETSIZE)
                .ok_or(EINVAL)?;
            let exception = fd_set(mem, args[3])?;
            if (0..count).any(|fd| bit(&exception, fd)) {
                return Err(ENOTSUP);
            }
            let wait = timeval_duration(mem, args[4])?.ok_or(ENOTSUP)?;
            for ptr in args[1..4].iter().copied().filter(|ptr| *ptr != 0) {
                keep(ptr, FD_BYTES)?;
            }
            keep(args[4], 16)?;
            wait
        } else {
            let count = args[1] as u32 as usize;
            if count > POLL_LIMIT {
                return Err(EINVAL);
            }
            let timeout = u64::try_from(args[2] as i32).map_err(|_| ENOTSUP)?;
            keep(args[0], count * POLLFD_BYTES)?;
            if let Some((_, data)) = inputs.first() {
                for item in data.chunks_exact(POLLFD_BYTES) {
                    let fd = i32::from_le_bytes(item[..4].try_into().unwrap());
                    let events = u16::from_le_bytes(item[4..6].try_into().unwrap());
                    if fd >= 0 && events & !(POLL_READ | POLLOUT | POLL_TERMINAL | POLL_NEVER) != 0
                    {
                        return Err(ENOTSUP);
                    }
                }
            }
            Duration::from_millis(timeout)
        };
        if wait.is_zero() || wait > Duration::from_secs(30) {
            return Err(ENOTSUP);
        }
        Ok(Self { inputs, wait })
    }

    pub(super) fn ranges(&self) -> Vec<(u64, usize)> {
        self.inputs
            .iter()
            .map(|(ptr, bytes)| (*ptr, bytes.len()))
            .collect()
    }

    pub(super) fn unchanged(&self, mem: &GuestMemory) -> bool {
        self.inputs.iter().all(|(ptr, original)| {
            mem.read_bytes(*ptr, original.len())
                .is_ok_and(|now| now == *original)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(
        mem: &mut GuestMemory,
        args: [u64; 8],
        probe: impl FnMut(i32, bool, bool) -> Result<TcpReady, u32>,
    ) -> AbiResult {
        select_at(mem, args, false, probe)
    }

    fn poll(
        mem: &mut GuestMemory,
        args: [u64; 8],
        probe: impl FnMut(i32, bool, bool) -> Result<TcpReady, u32>,
    ) -> AbiResult {
        poll_at(mem, args, false, probe)
    }

    fn setup() -> GuestMemory {
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem
    }

    fn set_fd(mem: &mut GuestMemory, ptr: u64, fd: usize) {
        let byte = ptr + (fd / 8) as u64;
        let old = mem.read_bytes(byte, 1).unwrap()[0];
        mem.write_bytes(byte, &[old | (1 << (fd % 8))]).unwrap();
    }

    fn get_fd(mem: &GuestMemory, ptr: u64, fd: usize) -> bool {
        mem.read_bytes(ptr + (fd / 8) as u64, 1).unwrap()[0] & (1 << (fd % 8)) != 0
    }

    #[test]
    fn guest_select_writes_exact_darwin_sets_from_readability_and_connect_errors() {
        let mut m = setup();
        for fd in [100, 103, 105] {
            set_fd(&mut m, 0x1100, fd);
        }
        for fd in [100, 101, 105, 511] {
            set_fd(&mut m, 0x1180, fd);
        }
        let mut calls = Vec::new();
        let got = select(
            &mut m,
            [106, 0x1100, 0x1180, 0, 0x1010, 0, 0, 0],
            |fd, r, w| {
                calls.push((fd, r, w));
                Ok(match fd {
                    100 => TcpReady {
                        readable: true,
                        writable: true,
                        ..Default::default()
                    },
                    101 => TcpReady {
                        error: true,
                        ..Default::default()
                    },
                    103 => TcpReady {
                        hangup: true,
                        ..Default::default()
                    },
                    _ => TcpReady::default(),
                })
            },
        );
        assert_eq!(got, Ok(4)); // both read/write bits on fd 100 count independently
        assert_eq!(
            calls,
            [
                (100, true, true),
                (101, false, true),
                (103, true, false),
                (105, true, true)
            ]
        );
        assert!(get_fd(&m, 0x1100, 100) && get_fd(&m, 0x1100, 103));
        assert!(get_fd(&m, 0x1180, 100) && get_fd(&m, 0x1180, 101));
        assert!(!get_fd(&m, 0x1100, 105) && !get_fd(&m, 0x1180, 105) && !get_fd(&m, 0x1180, 511));
    }

    #[test]
    fn guest_select_preserves_buffers_on_would_wait_or_bad_fd() {
        let mut m = setup();
        set_fd(&mut m, 0x1100, 100);
        m.write_u64(0x1010, 1).unwrap();
        let args = [101, 0x1100, 0, 0, 0x1010, 0, 0, 0];
        assert_eq!(
            select(&mut m, args, |_, _, _| Ok(TcpReady::default())),
            Err(45)
        );
        assert!(get_fd(&m, 0x1100, 100));
        assert_eq!(m.read_u64(0x1010).unwrap(), 1);
        assert_eq!(select(&mut m, args, |_, _, _| Err(9)), Err(9));
        assert!(get_fd(&m, 0x1100, 100));
        m.write_u32(0x1018, 1_000_000).unwrap();
        assert_eq!(
            select(&mut m, args, |_, _, _| panic!("invalid timeval probed")),
            Err(22)
        );
        m.write_bytes(0x1010, &[0; 16]).unwrap();
        assert_eq!(
            select(&mut m, args, |_, _, _| Ok(TcpReady::default())),
            Ok(0)
        );
        assert!(!get_fd(&m, 0x1100, 100));
        assert_eq!(
            select(
                &mut m,
                [101, 0x1fff, 0, 0, 0x1010, 0, 0, 0],
                |_, _, _| panic!("unmapped set probed")
            ),
            Err(14)
        );
    }

    #[test]
    fn guest_select_does_not_overwrite_an_aliased_timeout_buffer() {
        let mut m = setup();
        set_fd(&mut m, 0x1100, 100);
        assert_eq!(
            select(
                &mut m,
                [101, 0x1100, 0, 0, 0x1140, 0, 0, 0],
                |_, _, _| panic!("aliased request probed")
            ),
            Err(22)
        );
        assert!(get_fd(&m, 0x1100, 100));
        assert_eq!(m.read_bytes(0x1140, 16).unwrap(), [0; 16]);
    }

    #[test]
    fn guest_poll_records_terminal_bits_and_ignores_negative_inputs() {
        let mut m = setup();
        fn item(fd: i32, events: u16) -> Vec<u8> {
            [
                fd.to_le_bytes().as_slice(),
                &events.to_le_bytes(),
                &[0xa5; 2],
            ]
            .concat()
        }
        let data = [
            item(-1, 0xffff),
            item(101, 4),
            item(102, 1 | 64),
            item(103, 0),
            item(104, 0),
        ]
        .concat();
        m.write_bytes(0x1100, &data).unwrap();
        let mut calls = Vec::new();
        let got = poll(&mut m, [0x1100, 5, 0, 0, 0, 0, 0, 0], |fd, r, w| {
            calls.push((fd, r, w));
            match fd {
                101 => Ok(TcpReady {
                    writable: true,
                    ..Default::default()
                }),
                102 => Ok(TcpReady {
                    readable: true,
                    hangup: true,
                    ..Default::default()
                }),
                103 => Ok(TcpReady {
                    error: true,
                    ..Default::default()
                }),
                _ => Err(9),
            }
        });
        assert_eq!(got, Ok(4));
        assert_eq!(
            calls,
            [
                (101, false, true),
                (102, true, false),
                (103, false, false),
                (104, false, false)
            ]
        );
        for (i, want) in [0u16, 4, 1 | 64 | 16, 8, 32].into_iter().enumerate() {
            let at = 0x1100 + i as u64 * 8;
            assert_eq!(m.read_bytes(at + 6, 2).unwrap(), want.to_le_bytes());
            assert_eq!(m.read_bytes(at, 6).unwrap(), data[i * 8..i * 8 + 6]);
        }
    }

    #[test]
    fn guest_poll_rejects_unmodeled_urgent_events_and_never_fakes_wait_timeouts() {
        let mut m = setup();
        m.write_bytes(0x1100, &[100, 0, 0, 0, 2, 0, 0xa5, 0xa5])
            .unwrap();
        assert_eq!(
            poll(&mut m, [0x1100, 1, 0, 0, 0, 0, 0, 0], |_, _, _| panic!(
                "urgent event probed"
            )),
            Err(45)
        );
        m.write_bytes(0x1104, &[1, 0]).unwrap();
        assert_eq!(
            poll(&mut m, [0x1100, 1, 10, 0, 0, 0, 0, 0], |_, _, _| Ok(
                TcpReady::default()
            )),
            Err(45)
        );
        assert_eq!(m.read_bytes(0x1106, 2).unwrap(), [0xa5, 0xa5]);
        assert_eq!(
            poll(&mut m, [0x1100, 1, 10, 0, 0, 0, 0, 0], |_, _, _| Ok(
                TcpReady {
                    readable: true,
                    ..Default::default()
                }
            )),
            Ok(1)
        );
        assert_eq!(m.read_bytes(0x1106, 2).unwrap(), [1, 0]);
    }
}
