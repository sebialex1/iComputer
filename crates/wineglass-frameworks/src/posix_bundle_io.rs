//! Read-only Darwin POSIX descriptors backed only by AppContainer.files.
//! No host path is opened, canonicalized, or used to resolve guest input.
use super::{AppContainer, FrameworkState};
use std::sync::{Arc, Mutex};
use wineglass_runtime::stubs::{stub_handler, StubHandler, StubOutcome, StubRegistry};
use wineglass_runtime::GuestMemory;

// Writable per-app sandbox + /dev/null,/dev/zero (layered on this module).
#[cfg(unix)]
#[path = "posix_sandbox_io.rs"]
mod sandbox_io;

/// Install writable sandbox file IO. Call after `install` and after its
/// `close` wrapper has been registered; unhandled descriptors/paths fall
/// through to the handlers registered before.
#[cfg(unix)]
pub(super) fn install_sandbox(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    sandbox_io::install(reg, state);
}

// Darwin values, not the host CRT flags or errno namespace.
const ENOENT: u32 = 2;
const EBADF: u32 = 9;
const EACCES: u32 = 13;
const EFAULT: u32 = 14;
const ENOTDIR: u32 = 20;
const EISDIR: u32 = 21;
const EINVAL: u32 = 22;
const EMFILE: u32 = 24;
const EROFS: u32 = 30;
const ENAMETOOLONG: u32 = 63;
const EOVERFLOW: u32 = 84;

const O_ACCMODE: u32 = 0x0003;
const O_NONBLOCK: u32 = 0x0004;
const O_APPEND: u32 = 0x0008;
const O_NOFOLLOW: u32 = 0x0100;
const O_CREAT: u32 = 0x0200;
const O_TRUNC: u32 = 0x0400;
const O_EXCL: u32 = 0x0800;
const O_NOCTTY: u32 = 0x0002_0000;
const O_DIRECTORY: u32 = 0x0010_0000;
const O_CLOEXEC: u32 = 0x0100_0000;
const OPEN_ALLOWED: u32 = O_NONBLOCK | O_NOFOLLOW | O_NOCTTY | O_DIRECTORY | O_CLOEXEC;
const OPEN_MUTATES: u32 = O_APPEND | O_CREAT | O_TRUNC | O_EXCL;
const X_OK: u32 = 1;
const W_OK: u32 = 2;
const R_OK: u32 = 4;
const PATH_MAX: usize = 1024;
const MAX_READ: u64 = 4 * 1024 * 1024;
/// Largest single entropy read; short reads are valid POSIX behaviour.
const MAX_ENTROPY_READ: u64 = 4096;
/// Entry path marking a host-randomness descriptor (never a bundle key).
const ENTROPY_PATH: &str = "\0entropy";
const EIO: u32 = 5;
/// Per-call cap for SecRandomCopyBytes / CCRandomGenerateBytes.
const MAX_ENTROPY_FILL: u64 = 1 << 20;

fn is_entropy_device(raw: &str) -> bool {
    matches!(raw, "/dev/urandom" | "/dev/random" | "/dev/srandom")
}

fn host_random(buf: &mut [u8]) -> bool {
    getrandom::fill(buf).is_ok()
}

// Separate from standard streams, FILE* handles, and the SocketTable's normal
// descriptor sequence. This range belongs only to the per-registry provider.
const FIRST_FD: i32 = 0x4000_0000;
const FD_COUNT: usize = 128;

fn fail(errno: u32) -> StubOutcome {
    StubOutcome::ReturnWithErrno {
        value: u64::MAX,
        errno,
    }
}

struct Entry {
    path: String,
    offset: u64,
    /// FD_CLOEXEC / O_NONBLOCK bookkeeping (entropy fds only use it).
    cloexec: bool,
    nonblock: bool,
}

#[derive(Clone)]
pub(super) struct BundleDescriptors(Arc<Mutex<[Option<Entry>; FD_COUNT]>>);

fn slot(fd: i32) -> Option<usize> {
    let index = fd.checked_sub(FIRST_FD)?;
    (0..FD_COUNT as i32)
        .contains(&index)
        .then_some(index as usize)
}

impl BundleDescriptors {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(std::array::from_fn(|_| None))))
    }

    fn close(&self, fd: i32) -> Option<StubOutcome> {
        let index = slot(fd)?;
        Some(if self.0.lock().unwrap()[index].take().is_some() {
            StubOutcome::Return(0)
        } else {
            fail(EBADF)
        })
    }

    /// Keep the registry's original socket close handler. Obtain the old
    /// StubHandler before replacing it and pass that exact shared handler here.
    pub(super) fn wrap_close(&self, prior: Option<StubHandler>) -> StubHandler {
        let files = self.clone();
        stub_handler(move |a, mem, stdout| {
            if let Some(result) = files.close(a.args[0] as i32) {
                return result;
            }
            if let Some(handler) = &prior {
                return (handler.lock().unwrap())(a, mem, stdout);
            }
            fail(EBADF)
        })
    }
}

/// Install bundle open/read/lseek/access only. Wire the returned close adapter
/// before exposing the new descriptors; this function deliberately does not
/// replace the socket provider's existing close handler by itself.
pub(super) fn install(
    reg: &mut StubRegistry,
    state: Arc<Mutex<FrameworkState>>,
) -> BundleDescriptors {
    let descriptors = BundleDescriptors::new();
    let files = descriptors.clone();
    let fw = state.clone();
    let open = stub_handler(move |a, mem, _| {
        let raw = match guest_path(mem, a.args[0]) {
            Ok(raw) => raw,
            Err(error) => return fail(error),
        };
        let flags = a.args[1] as u32;
        if is_entropy_device(&raw) {
            if flags & O_ACCMODE != 0 || flags & OPEN_MUTATES != 0 {
                return fail(EACCES);
            }
            if flags & !OPEN_ALLOWED != 0 || flags & O_DIRECTORY != 0 {
                return fail(EINVAL);
            }
            let mut table = files.0.lock().unwrap();
            let Some(index) = table.iter().position(Option::is_none) else {
                return fail(EMFILE);
            };
            table[index] = Some(Entry {
                path: ENTROPY_PATH.to_owned(),
                offset: 0,
                cloexec: flags & O_CLOEXEC != 0,
                nonblock: flags & O_NONBLOCK != 0,
            });
            return StubOutcome::Return((FIRST_FD as usize + index) as u64);
        }
        let path = match bundle_path(&raw) {
            Ok(path) => path,
            Err(error) => return fail(error),
        };
        let mode = flags & O_ACCMODE;
        if mode == O_ACCMODE {
            return fail(EINVAL);
        }
        if mode != 0 || flags & OPEN_MUTATES != 0 {
            return fail(EROFS);
        }
        if flags & !OPEN_ALLOWED != 0 {
            return fail(EINVAL);
        }
        let fw = fw.lock().unwrap();
        let Some(container) = &fw.container else {
            return fail(ENOENT);
        };
        match path_kind(container, path) {
            Some(PathKind::Directory) => return fail(EISDIR),
            None => return fail(ENOENT),
            Some(PathKind::File) if flags & O_DIRECTORY != 0 => return fail(ENOTDIR),
            Some(PathKind::File) => {}
        }
        let mut table = files.0.lock().unwrap();
        let Some(index) = table.iter().position(Option::is_none) else {
            return fail(EMFILE);
        };
        table[index] = Some(Entry {
            path: path.to_owned(),
            offset: 0,
            cloexec: flags & O_CLOEXEC != 0,
            nonblock: flags & O_NONBLOCK != 0,
        });
        StubOutcome::Return((FIRST_FD as usize + index) as u64)
    });
    reg.register("open", open.clone());
    reg.register("open$NOCANCEL", open);

    let fallback = reg.registered_handler("fstat");
    let files = descriptors.clone();
    let fw = state.clone();
    reg.register(
        "fstat",
        stub_handler(move |a, mem, out| {
            let Some(index) = slot(a.args[0] as i32) else {
                return if let Some(handler) = &fallback {
                    handler.lock().unwrap()(a, mem, out)
                } else {
                    fail(EBADF)
                };
            };
            let fw = fw.lock().unwrap();
            let table = files.0.lock().unwrap();
            let Some(entry) = table[index].as_ref() else {
                return fail(EBADF);
            };
            if entry.path == ENTROPY_PATH {
                let mut stat = [0u8; 144];
                stat[4..6].copy_from_slice(&0o020666u16.to_le_bytes());
                stat[6..8].copy_from_slice(&1u16.to_le_bytes());
                return if mem.write_bytes(a.args[1], &stat).is_err() {
                    fail(EFAULT)
                } else {
                    StubOutcome::Return(0)
                };
            }
            let Some(bytes) = fw.container.as_ref().and_then(|c| c.files.get(&entry.path)) else {
                return fail(EBADF);
            };
            let mut stat = [0u8; 144];
            stat[4..6].copy_from_slice(&0o100444u16.to_le_bytes());
            stat[6..8].copy_from_slice(&1u16.to_le_bytes());
            stat[96..104].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
            if mem.write_bytes(a.args[1], &stat).is_err() {
                return fail(EFAULT);
            }
            StubOutcome::Return(0)
        }),
    );

    // The bundle namespace is intentionally disjoint from TCP and stdio.
    // Preserve both previous read symbols for every non-bundle FD.
    let prior = reg.registered_handler("read");
    let prior_nocancel = reg
        .registered_handler("read$NOCANCEL")
        .or_else(|| prior.clone());
    for (name, fallback) in [("read", prior), ("read$NOCANCEL", prior_nocancel)] {
        let files = descriptors.clone();
        let fw = state.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, out| {
                let Some(index) = slot(a.args[0] as i32) else {
                    return if let Some(handler) = &fallback {
                        handler.lock().unwrap()(a, mem, out)
                    } else {
                        fail(EBADF)
                    };
                };
                let fw = fw.lock().unwrap();
                let mut table = files.0.lock().unwrap();
                let Some(entry) = table[index].as_mut() else {
                    return fail(EBADF);
                };
                if entry.path == ENTROPY_PATH {
                    let count = a.args[2];
                    if count > i64::MAX as u64 {
                        return fail(EINVAL);
                    }
                    if count == 0 {
                        return StubOutcome::Return(0);
                    }
                    let n = count.min(MAX_ENTROPY_READ) as usize;
                    let mut buf = vec![0u8; n];
                    if !host_random(&mut buf) {
                        return fail(EIO);
                    }
                    if a.args[1] == 0 || mem.write_bytes(a.args[1], &buf).is_err() {
                        return fail(EFAULT);
                    }
                    return StubOutcome::Return(n as u64);
                }
                let Some(bytes) = fw.container.as_ref().and_then(|c| c.files.get(&entry.path))
                else {
                    return fail(EBADF);
                };
                let count = a.args[2];
                if count > i64::MAX as u64 {
                    return fail(EINVAL);
                }
                if count == 0 || entry.offset >= bytes.len() as u64 {
                    return StubOutcome::Return(0);
                }
                let start = entry.offset as usize;
                let n = count.min(MAX_READ).min((bytes.len() - start) as u64) as usize;
                let output = a.args[1];
                if output == 0 || mem.write_bytes(output, &bytes[start..start + n]).is_err() {
                    return fail(EFAULT);
                }
                entry.offset += n as u64;
                StubOutcome::Return(n as u64)
            }),
        );
    }

    let files = descriptors.clone();
    let fw = state.clone();
    reg.register(
        "lseek",
        stub_handler(move |a, _, _| {
            let Some(index) = slot(a.args[0] as i32) else {
                return fail(EBADF);
            };
            let fw = fw.lock().unwrap();
            let mut table = files.0.lock().unwrap();
            let Some(entry) = table[index].as_mut() else {
                return fail(EBADF);
            };
            if entry.path == ENTROPY_PATH {
                return fail(29); // ESPIPE
            }
            let Some(bytes) = fw.container.as_ref().and_then(|c| c.files.get(&entry.path)) else {
                return fail(EBADF);
            };
            let base = match a.args[2] as i32 {
                0 => 0,
                1 => entry.offset,
                2 => bytes.len() as u64,
                _ => return fail(EINVAL),
            };
            let offset = i128::from(base) + i128::from(a.args[1] as i64);
            if offset < 0 {
                return fail(EINVAL);
            }
            if offset > i128::from(i64::MAX) {
                return fail(EOVERFLOW);
            }
            // POSIX allows seeking beyond EOF without extending a file.
            entry.offset = offset as u64;
            StubOutcome::Return(entry.offset)
        }),
    );

    // pread: entropy ignores the offset; bundle files read without moving it.
    let prior = reg.registered_handler("pread");
    let prior_nocancel = reg
        .registered_handler("pread$NOCANCEL")
        .or_else(|| prior.clone());
    for (name, fallback) in [("pread", prior), ("pread$NOCANCEL", prior_nocancel)] {
        let files = descriptors.clone();
        let fw = state.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, out| {
                let Some(index) = slot(a.args[0] as i32) else {
                    return if let Some(handler) = &fallback {
                        handler.lock().unwrap()(a, mem, out)
                    } else {
                        fail(EBADF)
                    };
                };
                let fw = fw.lock().unwrap();
                let table = files.0.lock().unwrap();
                let Some(entry) = table[index].as_ref() else {
                    return fail(EBADF);
                };
                let count = a.args[2];
                if count > i64::MAX as u64 || (a.args[3] as i64) < 0 {
                    return fail(EINVAL);
                }
                if entry.path == ENTROPY_PATH {
                    return fail(29); // ESPIPE: character device is not seekable
                }
                let Some(bytes) = fw.container.as_ref().and_then(|c| c.files.get(&entry.path))
                else {
                    return fail(EBADF);
                };
                let start = a.args[3];
                if count == 0 || start >= bytes.len() as u64 {
                    return StubOutcome::Return(0);
                }
                let n = count.min(MAX_READ).min(bytes.len() as u64 - start) as usize;
                let start = start as usize;
                if a.args[1] == 0
                    || mem
                        .write_bytes(a.args[1], &bytes[start..start + n])
                        .is_err()
                {
                    return fail(EFAULT);
                }
                StubOutcome::Return(n as u64)
            }),
        );
    }

    install_entropy_stubs(reg);
    install_entropy_fd_ops(reg, descriptors.clone());

    reg.register(
        "access",
        stub_handler(move |a, mem, _| {
            let mode = a.args[1] as u32;
            if mode & !(X_OK | W_OK | R_OK) != 0 {
                return fail(EINVAL);
            }
            let raw = match guest_path(mem, a.args[0]) {
                Ok(raw) => raw,
                Err(error) => return fail(error),
            };
            let path = match bundle_path(&raw) {
                Ok(path) => path,
                Err(error) => return fail(error),
            };
            let fw = state.lock().unwrap();
            let Some(kind) = fw.container.as_ref().and_then(|c| path_kind(c, path)) else {
                return fail(ENOENT);
            };
            if mode & W_OK != 0 {
                return fail(EROFS);
            }
            if mode & X_OK != 0 && kind == PathKind::File {
                return fail(EACCES);
            }
            StubOutcome::Return(0)
        }),
    );
    descriptors
}

fn entropy_stat_bytes() -> [u8; 144] {
    let mut stat = [0u8; 144];
    stat[4..6].copy_from_slice(&0o020666u16.to_le_bytes());
    stat[6..8].copy_from_slice(&1u16.to_le_bytes());
    stat
}

/// stat/lstat/fcntl/poll on virtual entropy paths and descriptors; anything
/// else falls through to the previously registered handler.
fn install_entropy_fd_ops(reg: &mut StubRegistry, files: BundleDescriptors) {
    for name in [
        "stat",
        "stat$INODE64",
        "lstat",
        "lstat$INODE64",
        "stat64",
        "lstat64",
    ] {
        let prior = reg.registered_handler(name);
        reg.register(
            name,
            stub_handler(move |a, mem, out| {
                if let Ok(raw) = guest_path(mem, a.args[0]) {
                    if is_entropy_device(&raw) {
                        return if mem.write_bytes(a.args[1], &entropy_stat_bytes()).is_err() {
                            fail(EFAULT)
                        } else {
                            StubOutcome::Return(0)
                        };
                    }
                }
                match &prior {
                    Some(h) => h.lock().unwrap()(a, mem, out),
                    None => fail(ENOENT),
                }
            }),
        );
    }
    let prior = reg.registered_handler("fcntl");
    let table = files.clone();
    reg.register(
        "fcntl",
        stub_handler(move |a, mem, out| {
            if let Some(index) = slot(a.args[0] as i32) {
                let mut t = table.0.lock().unwrap();
                let Some(e) = t[index].as_mut() else {
                    return fail(EBADF);
                };
                return match a.args[1] as i32 {
                    1 => StubOutcome::Return(u64::from(e.cloexec)), // F_GETFD
                    2 => {
                        e.cloexec = a.args[2] & 1 != 0; // F_SETFD
                        StubOutcome::Return(0)
                    }
                    3 => StubOutcome::Return(if e.nonblock { u64::from(O_NONBLOCK) } else { 0 }),
                    4 => {
                        e.nonblock = a.args[2] as u32 & O_NONBLOCK != 0;
                        StubOutcome::Return(0)
                    }
                    _ => fail(EINVAL),
                };
            }
            match &prior {
                Some(h) => h.lock().unwrap()(a, mem, out),
                None => fail(EBADF),
            }
        }),
    );
    // poll: entropy devices are always readable/writable-ready; only handled
    // when every pollfd is a virtual descriptor, otherwise defer.
    let prior = reg.registered_handler("poll");
    reg.register(
        "poll",
        stub_handler(move |a, mem, out| {
            let (base, n) = (a.args[0], a.args[1]);
            let all_virtual = n > 0
                && n <= FD_COUNT as u64
                && (0..n).all(|i| {
                    mem.read_bytes(base + i * 8, 4)
                        .ok()
                        .map(|b| i32::from_le_bytes(b.try_into().unwrap()))
                        .and_then(slot)
                        .is_some_and(|ix| files.0.lock().unwrap()[ix].is_some())
                });
            if all_virtual {
                for i in 0..n {
                    let ev = mem.read_bytes(base + i * 8 + 4, 2).unwrap_or_default();
                    let ev = i16::from_le_bytes([ev[0], ev[1]]);
                    let _ = mem.write_bytes(base + i * 8 + 6, &(ev & 0x5).to_le_bytes());
                }
                return StubOutcome::Return(n);
            }
            match &prior {
                Some(h) => h.lock().unwrap()(a, mem, out),
                None => fail(EINVAL),
            }
        }),
    );
    for name in ["arc4random_stir", "arc4random_addrandom"] {
        reg.register(name, stub_handler(|_, _, _| StubOutcome::Return(0)));
    }
}

/// getentropy / arc4random family backed by host OS randomness.
fn install_entropy_stubs(reg: &mut StubRegistry) {
    // Darwin getentropy: at most 256 bytes per call, else EIO.
    reg.register(
        "getentropy",
        stub_handler(|a, mem, _| {
            let len = a.args[1];
            if len > 256 {
                return fail(EIO);
            }
            let mut buf = vec![0u8; len as usize];
            if !host_random(&mut buf) {
                return fail(EIO);
            }
            if len > 0 && (a.args[0] == 0 || mem.write_bytes(a.args[0], &buf).is_err()) {
                return fail(EFAULT);
            }
            StubOutcome::Return(0)
        }),
    );
    // int SecRandomCopyBytes(SecRandomRef, size_t count, void *bytes): 0 / -1.
    reg.register(
        "SecRandomCopyBytes",
        stub_handler(|a, mem, _| {
            let len = a.args[1];
            if len > MAX_ENTROPY_FILL {
                return fail(EINVAL);
            }
            let mut buf = vec![0u8; len as usize];
            if !host_random(&mut buf) {
                return StubOutcome::Return(u64::MAX);
            }
            if len > 0 && (a.args[2] == 0 || mem.write_bytes(a.args[2], &buf).is_err()) {
                return fail(EFAULT);
            }
            StubOutcome::Return(0)
        }),
    );
    // CCRNGStatus CCRandomGenerateBytes(void *bytes, size_t count): 0 ok.
    reg.register(
        "CCRandomGenerateBytes",
        stub_handler(|a, mem, _| {
            const K_CC_PARAM_ERROR: u64 = -4300i64 as u64;
            const K_CC_RNG_FAILURE: u64 = -4302i64 as u64;
            let len = a.args[1];
            if len > MAX_ENTROPY_FILL || (len > 0 && a.args[0] == 0) {
                return StubOutcome::Return(K_CC_PARAM_ERROR);
            }
            let mut buf = vec![0u8; len as usize];
            if !host_random(&mut buf) {
                return StubOutcome::Return(K_CC_RNG_FAILURE);
            }
            if len > 0 && mem.write_bytes(a.args[0], &buf).is_err() {
                return StubOutcome::Return(K_CC_PARAM_ERROR);
            }
            StubOutcome::Return(0)
        }),
    );
    reg.register(
        "arc4random",
        stub_handler(|_, _, _| {
            let mut b = [0u8; 4];
            host_random(&mut b);
            StubOutcome::Return(u64::from(u32::from_le_bytes(b)))
        }),
    );
    reg.register(
        "arc4random_buf",
        stub_handler(|a, mem, _| {
            // Bounded to the largest legitimate request this stub honours.
            let len = a.args[1].min(1 << 20) as usize;
            let mut buf = vec![0u8; len];
            host_random(&mut buf);
            if len > 0 && a.args[0] != 0 {
                let _ = mem.write_bytes(a.args[0], &buf);
            }
            StubOutcome::Return(0)
        }),
    );
    reg.register(
        "arc4random_uniform",
        stub_handler(|a, _, _| {
            let bound = a.args[0] as u32;
            if bound < 2 {
                return StubOutcome::Return(0);
            }
            // Rejection sampling to avoid modulo bias.
            let min = bound.wrapping_neg() % bound;
            loop {
                let mut b = [0u8; 4];
                host_random(&mut b);
                let r = u32::from_le_bytes(b);
                if r >= min {
                    return StubOutcome::Return(u64::from(r % bound));
                }
            }
        }),
    );
}

fn guest_path(memory: &GuestMemory, address: u64) -> Result<String, u32> {
    if address == 0 {
        return Err(EFAULT);
    }
    let mut bytes = Vec::new();
    for offset in 0..PATH_MAX {
        let at = address.checked_add(offset as u64).ok_or(EFAULT)?;
        let byte = memory.read_bytes(at, 1).map_err(|_| EFAULT)?[0];
        if byte == 0 {
            return String::from_utf8(bytes).map_err(|_| EINVAL);
        }
        bytes.push(byte);
    }
    Err(ENAMETOOLONG)
}

fn bundle_path(raw: &str) -> Result<&str, u32> {
    if raw.is_empty() {
        return Err(ENOENT);
    }
    if matches!(raw, "/app" | "/app/" | "." | "./") {
        return Ok("");
    }
    let path = if raw.starts_with('/') {
        raw.strip_prefix("/app/").ok_or(ENOENT)?
    } else {
        raw.strip_prefix("./").unwrap_or(raw)
    };
    if path.contains(['\\', ':']) || path.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return Err(EACCES);
    }
    Ok(path)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathKind {
    File,
    Directory,
}

fn path_kind(container: &AppContainer, name: &str) -> Option<PathKind> {
    if name.is_empty() {
        return Some(PathKind::Directory);
    }
    if container.files.contains_key(name) {
        return Some(PathKind::File);
    }
    // A directory can be demonstrated by a descendant in the in-memory map.
    let prefix = format!("{name}/");
    container
        .files
        .range(prefix.clone()..)
        .next()
        .filter(|(candidate, _)| candidate.starts_with(&prefix))
        .map(|_| PathKind::Directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn fixture() -> (StubRegistry, GuestMemory, Arc<AtomicUsize>) {
        let mut fw = FrameworkState::new();
        fw.container = Some(AppContainer {
            landscape: false,
            hidden: false,
            id: "fixture".into(),
            root: "<unused synthetic root>".into(),
            files: BTreeMap::from([("levels/one.bin".into(), Arc::new(b"abcdef".to_vec()))]),
        });
        let mut registry = StubRegistry::new();

        let old_calls = Arc::new(AtomicUsize::new(0));
        let count = old_calls.clone();
        let old = stub_handler(move |a, _, _| {
            count.fetch_add(1, Ordering::Relaxed);
            StubOutcome::Return(a.args[0] + 1)
        });
        registry.register("fstat", old.clone());
        let descriptors = install(&mut registry, Arc::new(Mutex::new(fw)));
        registry.register("close", descriptors.wrap_close(Some(old)));
        let mut memory = GuestMemory::new();
        memory.map_region(0x1000, 0x1000);
        memory
            .write_bytes(0x1000, b"/app/levels/one.bin\0")
            .unwrap();
        memory.write_bytes(0x1100, b"levels/one.bin\0").unwrap();
        (registry, memory, old_calls)
    }

    fn call(
        r: &mut StubRegistry,
        m: &mut GuestMemory,
        symbol: &str,
        a: u64,
        b: u64,
        c: u64,
    ) -> StubOutcome {
        r.dispatch(symbol, [a, b, c, 0, 0, 0, 0, 0], 0, 0, 0, m)
            .unwrap()
    }

    #[test]
    fn bundle_fstat_reports_size_and_preserves_other_descriptor_handlers() {
        let (mut r, mut m, old_calls) = fixture();
        let fd = FIRST_FD as u64;
        assert_eq!(
            call(&mut r, &mut m, "_fstat", 7, 0x1200, 0),
            StubOutcome::Return(8)
        );
        assert_eq!(old_calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            call(&mut r, &mut m, "_open", 0x1000, 0, 0),
            StubOutcome::Return(fd)
        );
        assert_eq!(
            call(&mut r, &mut m, "_fstat", fd, 0x1200, 0),
            StubOutcome::Return(0)
        );
        assert_eq!(m.read_u64(0x1200 + 96).unwrap(), 6);
        assert_eq!(m.read_bytes(0x1200 + 4, 4).unwrap(), [0x24, 0x81, 1, 0]);
        assert_eq!(call(&mut r, &mut m, "_fstat", fd, 0x3000, 0), fail(EFAULT));
        assert_eq!(
            call(&mut r, &mut m, "_close", fd, 0, 0),
            StubOutcome::Return(0)
        );
        assert_eq!(call(&mut r, &mut m, "_fstat", fd, 0x1200, 0), fail(EBADF));
        assert_eq!(old_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn read_seek_fault_and_close_preserve_fd_ownership() {
        let (mut r, mut m, old_calls) = fixture();
        let fd = FIRST_FD as u64;
        assert_eq!(
            call(&mut r, &mut m, "_open", 0x1000, 0, 0),
            StubOutcome::Return(fd)
        );
        assert_eq!(
            call(&mut r, &mut m, "_open$NOCANCEL", 0x1100, 0, 0),
            StubOutcome::Return(fd + 1)
        );
        assert_eq!(
            call(&mut r, &mut m, "_read", fd, 0x1200, 2),
            StubOutcome::Return(2)
        );
        assert_eq!(m.read_bytes(0x1200, 2).unwrap(), b"ab");
        assert_eq!(call(&mut r, &mut m, "_read", fd, 0x3000, 2), fail(EFAULT));
        assert_eq!(
            call(&mut r, &mut m, "_read$NOCANCEL", fd, 0x1200, 2),
            StubOutcome::Return(2)
        );
        assert_eq!(m.read_bytes(0x1200, 2).unwrap(), b"cd");
        assert_eq!(
            call(&mut r, &mut m, "_lseek", fd, (-2i64) as u64, 2),
            StubOutcome::Return(4)
        );
        assert_eq!(
            call(&mut r, &mut m, "_read", fd, 0x1200, 5),
            StubOutcome::Return(2)
        );
        assert_eq!(m.read_bytes(0x1200, 2).unwrap(), b"ef");
        assert_eq!(
            call(&mut r, &mut m, "_read", fd + 1, 0x1200, 1),
            StubOutcome::Return(1)
        );
        assert_eq!(m.read_bytes(0x1200, 1).unwrap(), b"a");
        assert_eq!(
            call(&mut r, &mut m, "_lseek", fd, 999, 0),
            StubOutcome::Return(999)
        );
        assert_eq!(
            call(&mut r, &mut m, "_read", fd, 0, 7),
            StubOutcome::Return(0)
        );
        assert_eq!(
            call(&mut r, &mut m, "_lseek", fd, (-1i64) as u64, 0),
            fail(EINVAL)
        );
        assert_eq!(
            call(&mut r, &mut m, "_lseek", fd, i64::MAX as u64, 2),
            fail(EOVERFLOW)
        );
        assert_eq!(
            call(&mut r, &mut m, "_close", fd, 0, 0),
            StubOutcome::Return(0)
        );
        assert_eq!(call(&mut r, &mut m, "_close", fd, 0, 0), fail(EBADF));
        assert_eq!(call(&mut r, &mut m, "_read", fd, 0x1200, 1), fail(EBADF));
        assert_eq!(old_calls.load(Ordering::Relaxed), 0);
        assert_eq!(
            call(&mut r, &mut m, "_close", 100, 0, 0),
            StubOutcome::Return(101)
        );
        assert_eq!(old_calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn installed_framework_preserves_owned_offline_tcp_read_and_close() {
        use wineglass_host::net::{BoundedTcp, TcpAccess};
        use wineglass_runtime::stubs::install_guest_tcp;

        let mut reg = StubRegistry::with_builtins();
        install_guest_tcp(&mut reg, BoundedTcp::new(TcpAccess::Offline));
        super::super::install_framework_stubs(
            &mut reg,
            Arc::new(Mutex::new(FrameworkState::new())),
        );
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        let StubOutcome::Return(fd) = call(&mut reg, &mut mem, "socket", 2, 1, 0) else {
            panic!("owned socket could not be allocated");
        };
        assert_eq!(
            call(&mut reg, &mut mem, "fcntl", fd, 4, u64::from(O_NONBLOCK)),
            StubOutcome::Return(0)
        );
        for name in ["_read", "_read$NOCANCEL"] {
            // The owned live socket is offline/unconnected, not an unknown
            // bundle handle. Its provider's ENOTCONN passes through.
            assert_eq!(call(&mut reg, &mut mem, name, fd, 0x1080, 1), fail(57));
        }
        assert_eq!(
            call(&mut reg, &mut mem, "_close", fd, 0, 0),
            StubOutcome::Return(0)
        );
        assert_eq!(
            call(&mut reg, &mut mem, "_read", fd, 0x1080, 1),
            fail(EBADF)
        );
        assert_eq!(
            call(&mut reg, &mut mem, "_read", 999, 0x1080, 1),
            fail(EBADF)
        );
    }

    #[test]
    fn validates_exact_paths_modes_and_virtual_access() {
        let (mut r, mut m, _) = fixture();
        for (name, errno) in [
            ("/outside/levels/one.bin", ENOENT),
            ("/app/../levels/one.bin", EACCES),
            ("/app//levels/one.bin", EACCES),
            ("levels\\one.bin", EACCES),
            ("levels/ONE.bin", ENOENT),
        ] {
            let raw = format!("{name}\0");
            m.write_bytes(0x1200, raw.as_bytes()).unwrap();
            assert_eq!(call(&mut r, &mut m, "_open", 0x1200, 0, 0), fail(errno));
        }
        assert_eq!(call(&mut r, &mut m, "_open", 0, 0, 0), fail(EFAULT));
        assert_eq!(call(&mut r, &mut m, "_open", 0x1000, 1, 0), fail(EROFS));
        assert_eq!(
            call(&mut r, &mut m, "_open", 0x1000, u64::from(O_CREAT), 0),
            fail(EROFS)
        );
        assert_eq!(
            call(&mut r, &mut m, "_access", 0x1000, u64::from(R_OK), 0),
            StubOutcome::Return(0)
        );
        assert_eq!(
            call(&mut r, &mut m, "_access", 0x1000, u64::from(W_OK), 0),
            fail(EROFS)
        );
        assert_eq!(
            call(&mut r, &mut m, "_access", 0x1000, u64::from(X_OK), 0),
            fail(EACCES)
        );
        m.write_bytes(0x1200, b"/app/levels\0").unwrap();
        assert_eq!(
            call(&mut r, &mut m, "_access", 0x1200, u64::from(X_OK), 0),
            StubOutcome::Return(0)
        );
        assert_eq!(call(&mut r, &mut m, "_open", 0x1200, 0, 0), fail(EISDIR));
        m.write_bytes(0x1400, &[b'x'; PATH_MAX]).unwrap();
        assert_eq!(
            call(&mut r, &mut m, "_open", 0x1400, 0, 0),
            fail(ENAMETOOLONG)
        );
    }

    #[test]
    fn descriptors_are_bounded_reusable_and_private_to_each_registry() {
        let (mut r, mut m, _) = fixture();
        for index in 0..FD_COUNT {
            assert_eq!(
                call(&mut r, &mut m, "_open", 0x1000, 0, 0),
                StubOutcome::Return(FIRST_FD as u64 + index as u64)
            );
        }
        assert_eq!(call(&mut r, &mut m, "_open", 0x1000, 0, 0), fail(EMFILE));
        let (mut other, mut other_mem, _) = fixture();
        assert_eq!(
            call(
                &mut other,
                &mut other_mem,
                "_read",
                FIRST_FD as u64,
                0x1200,
                1
            ),
            fail(EBADF)
        );
        assert_eq!(
            call(&mut r, &mut m, "_close", FIRST_FD as u64, 0, 0),
            StubOutcome::Return(0)
        );
        assert_eq!(
            call(&mut r, &mut m, "_open", 0x1000, 0, 0),
            StubOutcome::Return(FIRST_FD as u64)
        );
    }

    #[test]
    fn entropy_devices_serve_host_randomness_bounded() {
        let (mut r, mut m, _) = fixture();
        m.map_region(0x5000, 0x2000);
        m.write_bytes(0x1300, b"/dev/urandom\0").unwrap();
        m.write_bytes(0x1340, b"/dev/random\0").unwrap();
        for at in [0x1300u64, 0x1340] {
            let StubOutcome::Return(fd) = call(&mut r, &mut m, "open", at, 0, 0) else {
                panic!("entropy open");
            };
            assert_eq!(
                call(&mut r, &mut m, "read", fd, 0x5000, 64),
                StubOutcome::Return(64)
            );
            let a = m.read_bytes(0x5000, 64).unwrap();
            assert!(a.iter().any(|b| *b != 0));
            assert_eq!(
                call(&mut r, &mut m, "read", fd, 0x5000, 1 << 20),
                StubOutcome::Return(4096)
            );
            assert_eq!(call(&mut r, &mut m, "lseek", fd, 0, 0), fail(29));
            assert_eq!(
                call(&mut r, &mut m, "close", fd, 0, 0),
                StubOutcome::Return(0)
            );
        }
        assert_eq!(call(&mut r, &mut m, "open", 0x1300, 1, 0), fail(EACCES));
    }

    #[test]
    fn getentropy_and_arc4random_fill_and_bound() {
        let (mut r, mut m, _) = fixture();
        m.map_region(0x5000, 0x2000);
        assert_eq!(
            call(&mut r, &mut m, "getentropy", 0x5000, 32, 0),
            StubOutcome::Return(0)
        );
        assert!(m.read_bytes(0x5000, 32).unwrap().iter().any(|b| *b != 0));
        assert_eq!(
            call(&mut r, &mut m, "getentropy", 0x5000, 257, 0),
            fail(EIO)
        );
        assert_eq!(call(&mut r, &mut m, "getentropy", 0, 8, 0), fail(EFAULT));
        call(&mut r, &mut m, "arc4random_buf", 0x5100, 16, 0);
        assert!(m.read_bytes(0x5100, 16).unwrap().iter().any(|b| *b != 0));
        for _ in 0..200 {
            let StubOutcome::Return(v) = call(&mut r, &mut m, "arc4random_uniform", 10, 0, 0)
            else {
                panic!();
            };
            assert!(v < 10);
        }
        assert!(
            matches!(call(&mut r, &mut m, "arc4random", 0, 0, 0), StubOutcome::Return(v) if v <= u64::from(u32::MAX))
        );
    }

    #[test]
    fn entropy_srandom_pread_egd_and_other_devices() {
        let (mut r, mut m, _) = fixture();
        m.map_region(0x5000, 0x2000);
        m.write_bytes(0x1300, b"/dev/srandom\0").unwrap();
        m.write_bytes(0x1340, b"/dev/urandom\0").unwrap();
        m.write_bytes(0x1380, b"/var/run/egd-pool\0").unwrap();
        m.write_bytes(0x13c0, b"/dev/egd-pool\0").unwrap();
        m.write_bytes(0x1500, b"/dev/null\0/dev/zero\0/dev/tty\0/dev/stdin\0")
            .unwrap();
        assert_eq!(call(&mut r, &mut m, "open", 0x1380, 0, 0), fail(ENOENT));
        assert_eq!(call(&mut r, &mut m, "open", 0x13c0, 0, 0), fail(ENOENT));
        for at in [0x1500u64, 0x150a, 0x1515, 0x151e] {
            assert_eq!(call(&mut r, &mut m, "open", at, 0, 0), fail(ENOENT));
        }
        let StubOutcome::Return(fd) = call(&mut r, &mut m, "open", 0x1300, 0, 0) else {
            panic!("srandom open");
        };
        // fstat looks like a character device (S_IFCHR).
        m.write_bytes(0x6000, &[0xff; 144]).unwrap();
        assert_eq!(
            call(&mut r, &mut m, "fstat", fd, 0x6000, 0),
            StubOutcome::Return(0)
        );
        let mode = u16::from_le_bytes(m.read_bytes(0x6004, 2).unwrap().try_into().unwrap());
        assert_eq!(mode & 0o170000, 0o020000);
        // Never EOF, non-constant across calls, bounded per call.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..8 {
            assert_eq!(
                call(&mut r, &mut m, "read", fd, 0x5000, 32),
                StubOutcome::Return(32)
            );
            seen.insert(m.read_bytes(0x5000, 32).unwrap());
        }
        assert_eq!(seen.len(), 8);
        assert_eq!(
            call(&mut r, &mut m, "read", fd, 0x5000, u64::MAX >> 1),
            StubOutcome::Return(MAX_ENTROPY_READ)
        );
        assert_eq!(
            call(&mut r, &mut m, "read", fd, 0x5000, u64::MAX),
            fail(EINVAL)
        );
        assert_eq!(
            call(&mut r, &mut m, "close", fd, 0, 0),
            StubOutcome::Return(0)
        );
        assert_eq!(call(&mut r, &mut m, "read", fd, 0x5000, 8), fail(EBADF));
        // pread on a bundle file does not move the offset.
        let StubOutcome::Return(b) = call(&mut r, &mut m, "open", 0x1000, 0, 0) else {
            panic!();
        };
        assert_eq!(
            call(&mut r, &mut m, "pread", b, 0x5000, 2),
            StubOutcome::Return(2)
        );
        let _ = r.dispatch("pread", [b, 0x5000, 3, 2, 0, 0, 0, 0], 0, 0, 0, &mut m);
        assert_eq!(m.read_bytes(0x5000, 3).unwrap(), b"cde");
        // Secure-random frameworks entry points.
        assert_eq!(
            call(&mut r, &mut m, "SecRandomCopyBytes", 0, 48, 0x5000),
            StubOutcome::Return(0)
        );
        assert!(m.read_bytes(0x5000, 48).unwrap().iter().any(|b| *b != 0));
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "SecRandomCopyBytes",
                0,
                (1 << 20) + 1,
                0x5000
            ),
            fail(EINVAL)
        );
        assert_eq!(
            call(&mut r, &mut m, "CCRandomGenerateBytes", 0x5800, 48, 0),
            StubOutcome::Return(0)
        );
        assert!(m.read_bytes(0x5800, 48).unwrap().iter().any(|b| *b != 0));
        assert_eq!(
            call(&mut r, &mut m, "CCRandomGenerateBytes", 0, 4, 0),
            StubOutcome::Return(-4300i64 as u64)
        );
    }

    #[test]
    fn entropy_fd_ops_stat_fcntl_poll_cloexec() {
        let (mut r, mut m, _) = fixture();
        m.map_region(0x5000, 0x2000);
        m.write_bytes(0x1300, b"/dev/urandom\0").unwrap();
        // path stat looks like a char device with 0666.
        assert_eq!(
            call(&mut r, &mut m, "stat", 0x1300, 0x6000, 0),
            StubOutcome::Return(0)
        );
        let mode = u16::from_le_bytes(m.read_bytes(0x6004, 2).unwrap().try_into().unwrap());
        assert_eq!(mode, 0o020666);
        let StubOutcome::Return(fd) = call(&mut r, &mut m, "open", 0x1300, u64::from(O_CLOEXEC), 0)
        else {
            panic!("open");
        };
        assert_eq!(
            call(&mut r, &mut m, "fcntl", fd, 1, 0),
            StubOutcome::Return(1)
        );
        assert_eq!(
            call(&mut r, &mut m, "fcntl", fd, 2, 0),
            StubOutcome::Return(0)
        );
        assert_eq!(
            call(&mut r, &mut m, "fcntl", fd, 1, 0),
            StubOutcome::Return(0)
        );
        // poll: POLLIN requested -> POLLIN reported.
        let mut pfd = (fd as i32).to_le_bytes().to_vec();
        pfd.extend_from_slice(&1i16.to_le_bytes());
        pfd.extend_from_slice(&0i16.to_le_bytes());
        m.write_bytes(0x5800, &pfd).unwrap();
        assert_eq!(
            call(&mut r, &mut m, "poll", 0x5800, 1, 0),
            StubOutcome::Return(1)
        );
        assert_eq!(m.read_bytes(0x5806, 2).unwrap(), 1i16.to_le_bytes());
        // short-read tolerant: huge request returns capped count, never EOF.
        assert_eq!(
            call(&mut r, &mut m, "read", fd, 0x5000, 1 << 20),
            StubOutcome::Return(MAX_ENTROPY_READ)
        );
        assert_eq!(
            call(&mut r, &mut m, "close", fd, 0, 0),
            StubOutcome::Return(0)
        );
        assert_eq!(call(&mut r, &mut m, "close", fd, 0, 0), fail(EBADF));
        assert_eq!(call(&mut r, &mut m, "fcntl", fd, 1, 0), fail(EBADF));
    }
}
