//! Writable POSIX file IO for the guest, confined to the per-app sandbox
//! (`/home/{Documents,Library,tmp}` under `AppContainer.root`) plus the
//! `/dev/null` and `/dev/zero` character devices.
//!
//! Layered on top of `posix_bundle_io`: `install` must run after it (and after
//! its `close` wrapper is registered). Every handler serves only its own
//! descriptor range / path namespace and otherwise delegates to the handler it
//! replaced, so bundle files, entropy devices and sockets keep working.
//! Path validation and symlink/traversal refusal live in
//! `wineglass_host::app_storage::sandbox`; this file only does guest ABI work.
use super::FrameworkState;
use std::os::unix::fs::FileExt;
use std::sync::{Arc, Mutex};
use wineglass_host::app_storage::sandbox::{self as sbx, Kind, OpenOpts, Opened, Sandbox};
use wineglass_runtime::stubs::{stub_handler, StubArgs, StubHandler, StubOutcome, StubRegistry};
use wineglass_runtime::GuestMemory;

const EBADF: u32 = 9;
const EFAULT: u32 = 14;
const EXDEV: u32 = 18;
const EINVAL: u32 = 22;
const EMFILE: u32 = 24;
const ENOENT: u32 = 2;
const ENOTDIR: u32 = 20;
const EISDIR: u32 = 21;
const EACCES: u32 = 13;
const EEXIST: u32 = 17;
const EFBIG: u32 = 27;
const ENAMETOOLONG: u32 = 63;

const O_ACCMODE: u32 = 3;
const O_NONBLOCK: u32 = 0x4;
const O_APPEND: u32 = 0x8;
const O_SHLOCK: u32 = 0x10;
const O_EXLOCK: u32 = 0x20;
const O_NOFOLLOW: u32 = 0x100;
const O_CREAT: u32 = 0x200;
const O_TRUNC: u32 = 0x400;
const O_EXCL: u32 = 0x800;
const O_SYNC: u32 = 0x80;
const O_NOCTTY: u32 = 0x20000;
const O_DIRECTORY: u32 = 0x100000;
const O_CLOEXEC: u32 = 0x1000000;
const OPEN_KNOWN: u32 = O_ACCMODE
    | O_NONBLOCK
    | O_APPEND
    | O_SHLOCK
    | O_EXLOCK
    | O_NOFOLLOW
    | O_CREAT
    | O_TRUNC
    | O_EXCL
    | O_SYNC
    | O_NOCTTY
    | O_DIRECTORY
    | O_CLOEXEC;

const PATH_MAX: usize = 1024;
const MAX_IO: u64 = 4 * 1024 * 1024;
const MAX_ZERO: u64 = 1024 * 1024;
const FD_COUNT: usize = 256;
const DIR_COUNT: usize = 64;
/// Distinct from posix_bundle_io (0x4000_0000..+128) and the socket table.
const FIRST_FD: i32 = 0x4000_0100;
/// Opaque DIR* values; never dereferenced by the host.
const FIRST_DIR: u64 = 0x4000_2000;
const DIRENT_SIZE: u64 = 1048;

fn fail(errno: u32) -> StubOutcome {
    StubOutcome::ReturnWithErrno {
        value: u64::MAX,
        errno,
    }
}

enum Fd {
    File {
        file: std::fs::File,
        offset: u64,
        append: bool,
        read: bool,
        write: bool,
        nonblock: bool,
        cloexec: bool,
        vpath: String,
    },
    Dir {
        vpath: String,
        cloexec: bool,
    },
    Null,
    Zero,
}

struct DirStream {
    entries: Vec<(String, Kind)>,
    pos: usize,
    dirent: u64,
}

#[derive(Default)]
struct Table {
    fds: Vec<Option<Fd>>,
    dirs: Vec<Option<DirStream>>,
    spare_dirents: Vec<u64>,
    sandbox: Option<Sandbox>,
}

type Shared = Arc<Mutex<Table>>;

fn fd_slot(fd: i32) -> Option<usize> {
    let i = fd.checked_sub(FIRST_FD)?;
    (0..FD_COUNT as i32).contains(&i).then_some(i as usize)
}

fn dir_slot(handle: u64) -> Option<usize> {
    let i = handle.checked_sub(FIRST_DIR)?;
    (i < DIR_COUNT as u64).then_some(i as usize)
}

fn sandbox(state: &Mutex<FrameworkState>, t: &mut Table) -> Result<Sandbox, u32> {
    let root = state
        .lock()
        .unwrap()
        .container
        .as_ref()
        .map(|c| c.root.clone())
        .ok_or(ENOENT)?;
    if let Some(s) = &t.sandbox {
        if s.root() == root.as_path() {
            return Ok(s.clone());
        }
    }
    let s = Sandbox::new(root).map_err(|_| EACCES)?;
    t.sandbox = Some(s.clone());
    Ok(s)
}

fn guest_path(mem: &GuestMemory, address: u64) -> Result<String, u32> {
    if address == 0 {
        return Err(EFAULT);
    }
    let mut bytes = Vec::new();
    for offset in 0..PATH_MAX {
        let at = address.checked_add(offset as u64).ok_or(EFAULT)?;
        let byte = mem.read_bytes(at, 1).map_err(|_| EFAULT)?[0];
        if byte == 0 {
            return String::from_utf8(bytes).map_err(|_| EINVAL);
        }
        bytes.push(byte);
    }
    Err(ENAMETOOLONG)
}

fn in_home(p: &str) -> bool {
    p == "/home" || p.starts_with("/home/")
}

fn device(p: &str) -> Option<Fd> {
    match p {
        "/dev/null" => Some(Fd::Null),
        "/dev/zero" => Some(Fd::Zero),
        _ => None,
    }
}

fn delegate(
    prior: &Option<StubHandler>,
    a: &StubArgs,
    mem: &mut GuestMemory,
    out: &mut Vec<u8>,
    default_errno: u32,
) -> StubOutcome {
    match prior {
        Some(h) => (h.lock().unwrap())(a, mem, out),
        None => fail(default_errno),
    }
}

fn stat_bytes(
    kind: Option<Kind>,
    chr: Option<u32>,
    size: u64,
    ino: u64,
    mt: (i64, i64),
) -> [u8; 144] {
    let mut s = [0u8; 144];
    let mode: u16 = match (kind, chr) {
        (_, Some(_)) => 0o020666,
        (Some(Kind::Dir), _) => 0o040755,
        _ => 0o100644,
    };
    s[4..6].copy_from_slice(&mode.to_le_bytes());
    s[6..8].copy_from_slice(&1u16.to_le_bytes());
    s[8..16].copy_from_slice(&ino.to_le_bytes());
    s[16..20].copy_from_slice(&501u32.to_le_bytes());
    s[20..24].copy_from_slice(&20u32.to_le_bytes());
    s[24..28].copy_from_slice(&chr.unwrap_or(0).to_le_bytes());
    for off in [32usize, 48, 64, 80] {
        s[off..off + 8].copy_from_slice(&mt.0.to_le_bytes());
        s[off + 8..off + 16].copy_from_slice(&mt.1.to_le_bytes());
    }
    s[96..104].copy_from_slice(&size.to_le_bytes());
    s[104..112].copy_from_slice(&size.div_ceil(512).to_le_bytes());
    s[112..116].copy_from_slice(&4096u32.to_le_bytes());
    s
}

const NULL_RDEV: u32 = (3 << 24) | 2;
const ZERO_RDEV: u32 = (3 << 24) | 3;

fn fd_stat(fd: &Fd) -> Result<[u8; 144], u32> {
    Ok(match fd {
        Fd::Null => stat_bytes(None, Some(NULL_RDEV), 0, 2, (0, 0)),
        Fd::Zero => stat_bytes(None, Some(ZERO_RDEV), 0, 3, (0, 0)),
        Fd::Dir { .. } => stat_bytes(Some(Kind::Dir), None, 0, 1, (0, 0)),
        Fd::File { file, .. } => {
            let m = file.metadata().map_err(|e| sbx::darwin_errno(&e))?;
            use std::os::unix::fs::MetadataExt;
            stat_bytes(
                Some(Kind::File),
                None,
                m.len(),
                m.ino(),
                (m.mtime(), m.mtime_nsec()),
            )
        }
    })
}

fn put(mem: &mut GuestMemory, addr: u64, bytes: &[u8]) -> StubOutcome {
    if addr == 0 || mem.write_bytes(addr, bytes).is_err() {
        fail(EFAULT)
    } else {
        StubOutcome::Return(0)
    }
}

fn io_err(e: std::io::Error) -> StubOutcome {
    fail(sbx::darwin_errno(&e))
}

/// Shared read path for read/pread. `at` = explicit offset for pread.
fn do_read(fd: &mut Fd, a: &StubArgs, mem: &mut GuestMemory, at: Option<u64>) -> StubOutcome {
    let count = a.args[2];
    if count > i64::MAX as u64 {
        return fail(EINVAL);
    }
    match fd {
        Fd::Null => StubOutcome::Return(0),
        Fd::Zero => {
            let n = count.min(MAX_ZERO) as usize;
            if n == 0 {
                return StubOutcome::Return(0);
            }
            match put(mem, a.args[1], &vec![0u8; n]) {
                StubOutcome::Return(_) => StubOutcome::Return(n as u64),
                e => e,
            }
        }
        Fd::Dir { .. } => fail(EISDIR),
        Fd::File {
            file, offset, read, ..
        } => {
            if !*read {
                return fail(EBADF);
            }
            let pos = at.unwrap_or(*offset);
            let n = count.min(MAX_IO) as usize;
            if n == 0 {
                return StubOutcome::Return(0);
            }
            let mut buf = vec![0u8; n];
            let got = match file.read_at(&mut buf, pos) {
                Ok(g) => g,
                Err(e) => return io_err(e),
            };
            if got > 0 {
                if let StubOutcome::ReturnWithErrno { .. } = put(mem, a.args[1], &buf[..got]) {
                    return fail(EFAULT);
                }
            }
            if at.is_none() {
                *offset += got as u64;
            }
            StubOutcome::Return(got as u64)
        }
    }
}

fn do_write(fd: &mut Fd, a: &StubArgs, mem: &mut GuestMemory, at: Option<u64>) -> StubOutcome {
    let count = a.args[2];
    if count > i64::MAX as u64 {
        return fail(EINVAL);
    }
    match fd {
        Fd::Null | Fd::Zero => StubOutcome::Return(count),
        Fd::Dir { .. } => fail(EBADF),
        Fd::File {
            file,
            offset,
            append,
            write,
            ..
        } => {
            if !*write {
                return fail(EBADF);
            }
            let n = count.min(MAX_IO);
            if n == 0 {
                return StubOutcome::Return(0);
            }
            let Ok(data) = mem.read_bytes(a.args[1], n as usize) else {
                return fail(EFAULT);
            };
            let pos = if *append && at.is_none() {
                match file.metadata() {
                    Ok(m) => m.len(),
                    Err(e) => return io_err(e),
                }
            } else {
                at.unwrap_or(*offset)
            };
            if pos.saturating_add(n) > sbx::MAX_FILE_BYTES {
                return fail(EFBIG);
            }
            if let Err(e) = file.write_all_at(&data, pos) {
                return io_err(e);
            }
            if at.is_none() {
                *offset = pos + n;
            }
            StubOutcome::Return(n)
        }
    }
}

pub(super) fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    let table: Shared = Arc::new(Mutex::new(Table {
        fds: (0..FD_COUNT).map(|_| None).collect(),
        dirs: (0..DIR_COUNT).map(|_| None).collect(),
        ..Default::default()
    }));

    // ---- open / creat -----------------------------------------------------
    for name in ["open", "open$NOCANCEL", "creat"] {
        let prior = reg.registered_handler(name);
        let (t, st) = (table.clone(), state.clone());
        let is_creat = name == "creat";
        reg.register(
            name,
            stub_handler(move |a, mem, out| {
                let Ok(raw) = guest_path(mem, a.args[0]) else {
                    return delegate(&prior, a, mem, out, EFAULT);
                };
                let dev = device(&raw);
                if dev.is_none() && !in_home(&raw) {
                    return delegate(&prior, a, mem, out, ENOENT);
                }
                let flags = if is_creat {
                    O_CREAT | O_TRUNC | 1
                } else {
                    a.args[1] as u32
                };
                let acc = flags & O_ACCMODE;
                if acc == O_ACCMODE || flags & !OPEN_KNOWN != 0 {
                    return fail(EINVAL);
                }
                let mut t = t.lock().unwrap();
                let Some(index) = t.fds.iter().position(Option::is_none) else {
                    return fail(EMFILE);
                };
                let entry = if let Some(d) = dev {
                    if flags & O_CREAT != 0 && flags & O_EXCL != 0 {
                        return fail(EEXIST);
                    }
                    if flags & O_DIRECTORY != 0 {
                        return fail(ENOTDIR);
                    }
                    d
                } else {
                    let sb = match sandbox(&st, &mut t) {
                        Ok(s) => s,
                        Err(e) => return fail(e),
                    };
                    let opts = OpenOpts {
                        read: acc != 1,
                        write: acc != 0,
                        create: flags & O_CREAT != 0,
                        excl: flags & O_EXCL != 0,
                        trunc: flags & O_TRUNC != 0,
                        append: flags & O_APPEND != 0,
                        must_be_dir: flags & O_DIRECTORY != 0,
                    };
                    match sb.open(&raw, opts) {
                        Ok(Opened::File(file)) => Fd::File {
                            file,
                            offset: 0,
                            append: opts.append,
                            read: opts.read,
                            write: opts.write,
                            nonblock: flags & O_NONBLOCK != 0,
                            cloexec: flags & O_CLOEXEC != 0,
                            vpath: raw,
                        },
                        Ok(Opened::Dir) => Fd::Dir {
                            vpath: raw,
                            cloexec: flags & O_CLOEXEC != 0,
                        },
                        Err(e) => return fail(e),
                    }
                };
                t.fds[index] = Some(entry);
                StubOutcome::Return((FIRST_FD as usize + index) as u64)
            }),
        );
    }

    // ---- close ------------------------------------------------------------
    for name in ["close", "close$NOCANCEL"] {
        let prior = reg.registered_handler(name);
        let t = table.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, out| {
                if let Some(i) = fd_slot(a.args[0] as i32) {
                    return if t.lock().unwrap().fds[i].take().is_some() {
                        StubOutcome::Return(0)
                    } else {
                        fail(EBADF)
                    };
                }
                delegate(&prior, a, mem, out, EBADF)
            }),
        );
    }

    // ---- read / write / pread / pwrite -----------------------------------
    for name in [
        "read",
        "read$NOCANCEL",
        "write",
        "write$NOCANCEL",
        "pread",
        "pread$NOCANCEL",
        "pwrite",
        "pwrite$NOCANCEL",
    ] {
        let prior = reg.registered_handler(name);
        let t = table.clone();
        let writing = name.starts_with("pwrite") || name.starts_with("write");
        let positional = name.starts_with('p');
        reg.register(
            name,
            stub_handler(move |a, mem, out| {
                let Some(i) = fd_slot(a.args[0] as i32) else {
                    return delegate(&prior, a, mem, out, EBADF);
                };
                let mut t = t.lock().unwrap();
                let Some(fd) = t.fds[i].as_mut() else {
                    return fail(EBADF);
                };
                let at = if positional {
                    if (a.args[3] as i64) < 0 {
                        return fail(EINVAL);
                    }
                    Some(a.args[3])
                } else {
                    None
                };
                if writing {
                    do_write(fd, a, mem, at)
                } else {
                    do_read(fd, a, mem, at)
                }
            }),
        );
    }

    // ---- lseek ------------------------------------------------------------
    {
        let prior = reg.registered_handler("lseek");
        let t = table.clone();
        reg.register(
            "lseek",
            stub_handler(move |a, mem, out| {
                let Some(i) = fd_slot(a.args[0] as i32) else {
                    return delegate(&prior, a, mem, out, EBADF);
                };
                let mut t = t.lock().unwrap();
                match t.fds[i].as_mut() {
                    None => fail(EBADF),
                    Some(Fd::Null | Fd::Zero) => StubOutcome::Return(0),
                    Some(Fd::Dir { .. }) => fail(EISDIR),
                    Some(Fd::File { file, offset, .. }) => {
                        let base = match a.args[2] as i32 {
                            0 => 0,
                            1 => *offset,
                            2 => match file.metadata() {
                                Ok(m) => m.len(),
                                Err(e) => return io_err(e),
                            },
                            _ => return fail(EINVAL),
                        };
                        let to = i128::from(base) + i128::from(a.args[1] as i64);
                        if to < 0 {
                            return fail(EINVAL);
                        }
                        if to > i128::from(i64::MAX) {
                            return fail(84);
                        }
                        *offset = to as u64;
                        StubOutcome::Return(*offset)
                    }
                }
            }),
        );
    }

    // ---- fstat ------------------------------------------------------------
    for name in ["fstat", "fstat$INODE64", "fstat64"] {
        let prior = reg.registered_handler(name);
        let t = table.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, out| {
                let Some(i) = fd_slot(a.args[0] as i32) else {
                    return delegate(&prior, a, mem, out, EBADF);
                };
                let t = t.lock().unwrap();
                let Some(fd) = t.fds[i].as_ref() else {
                    return fail(EBADF);
                };
                match fd_stat(fd) {
                    Ok(s) => put(mem, a.args[1], &s),
                    Err(e) => fail(e),
                }
            }),
        );
    }

    // ---- stat / lstat / access (path based) --------------------------------
    for name in [
        "stat",
        "stat$INODE64",
        "lstat",
        "lstat$INODE64",
        "stat64",
        "lstat64",
    ] {
        let prior = reg.registered_handler(name);
        let (t, st) = (table.clone(), state.clone());
        reg.register(
            name,
            stub_handler(move |a, mem, out| {
                let Ok(raw) = guest_path(mem, a.args[0]) else {
                    return delegate(&prior, a, mem, out, EFAULT);
                };
                if let Some(d) = device(&raw) {
                    return match fd_stat(&d) {
                        Ok(s) => put(mem, a.args[1], &s),
                        Err(e) => fail(e),
                    };
                }
                if !in_home(&raw) {
                    return delegate(&prior, a, mem, out, ENOENT);
                }
                let mut t = t.lock().unwrap();
                let sb = match sandbox(&st, &mut t) {
                    Ok(s) => s,
                    Err(e) => return fail(e),
                };
                match sb.stat(&raw) {
                    Ok(m) => put(
                        mem,
                        a.args[1],
                        &stat_bytes(Some(m.kind), None, m.size, m.ino, (m.mtime, m.mtime_nsec)),
                    ),
                    Err(e) => fail(e),
                }
            }),
        );
    }
    {
        let prior = reg.registered_handler("access");
        let (t, st) = (table.clone(), state.clone());
        reg.register(
            "access",
            stub_handler(move |a, mem, out| {
                let Ok(raw) = guest_path(mem, a.args[0]) else {
                    return delegate(&prior, a, mem, out, EFAULT);
                };
                let mode = a.args[1] as u32;
                if device(&raw).is_some() {
                    return if mode & !7 != 0 {
                        fail(EINVAL)
                    } else {
                        StubOutcome::Return(0)
                    };
                }
                if !in_home(&raw) {
                    return delegate(&prior, a, mem, out, ENOENT);
                }
                if mode & !7 != 0 {
                    return fail(EINVAL);
                }
                let mut t = t.lock().unwrap();
                let sb = match sandbox(&st, &mut t) {
                    Ok(s) => s,
                    Err(e) => return fail(e),
                };
                match sb.stat(&raw) {
                    Ok(m) if mode & 1 != 0 && m.kind == Kind::File => fail(EACCES),
                    Ok(_) => StubOutcome::Return(0),
                    Err(e) => fail(e),
                }
            }),
        );
    }

    // ---- mkdir / rmdir / unlink / rename / truncate ------------------------
    type PathOp = fn(&Sandbox, &str, &StubArgs) -> Result<(), u32>;
    let ops: [(&str, PathOp); 4] = [
        ("mkdir", |s, p, _| s.mkdir(p)),
        ("rmdir", |s, p, _| s.rmdir(p)),
        ("unlink", |s, p, _| s.unlink(p)),
        ("truncate", |s, p, a| {
            if (a.args[1] as i64) < 0 {
                return Err(EINVAL);
            }
            s.truncate(p, a.args[1])
        }),
    ];
    for (name, op) in ops {
        let prior = reg.registered_handler(name);
        let (t, st) = (table.clone(), state.clone());
        reg.register(
            name,
            stub_handler(move |a, mem, out| {
                let Ok(raw) = guest_path(mem, a.args[0]) else {
                    return delegate(&prior, a, mem, out, EFAULT);
                };
                if !in_home(&raw) {
                    return delegate(&prior, a, mem, out, ENOENT);
                }
                let mut t = t.lock().unwrap();
                let sb = match sandbox(&st, &mut t) {
                    Ok(s) => s,
                    Err(e) => return fail(e),
                };
                match op(&sb, &raw, a) {
                    Ok(()) => StubOutcome::Return(0),
                    Err(e) => fail(e),
                }
            }),
        );
    }
    {
        let prior = reg.registered_handler("rename");
        let (t, st) = (table.clone(), state.clone());
        reg.register(
            "rename",
            stub_handler(move |a, mem, out| {
                let (Ok(from), Ok(to)) = (guest_path(mem, a.args[0]), guest_path(mem, a.args[1]))
                else {
                    return delegate(&prior, a, mem, out, EFAULT);
                };
                match (in_home(&from), in_home(&to)) {
                    (false, false) => delegate(&prior, a, mem, out, ENOENT),
                    (true, true) => {
                        let mut t = t.lock().unwrap();
                        let sb = match sandbox(&st, &mut t) {
                            Ok(s) => s,
                            Err(e) => return fail(e),
                        };
                        match sb.rename(&from, &to) {
                            Ok(()) => StubOutcome::Return(0),
                            Err(e) => fail(e),
                        }
                    }
                    _ => fail(EXDEV),
                }
            }),
        );
    }

    // ---- ftruncate / fsync / flock / fcntl ---------------------------------
    {
        let prior = reg.registered_handler("ftruncate");
        let t = table.clone();
        reg.register(
            "ftruncate",
            stub_handler(move |a, mem, out| {
                let Some(i) = fd_slot(a.args[0] as i32) else {
                    return delegate(&prior, a, mem, out, EBADF);
                };
                let t = t.lock().unwrap();
                match t.fds[i].as_ref() {
                    None => fail(EBADF),
                    Some(Fd::File {
                        file, write: true, ..
                    }) => {
                        let len = a.args[1];
                        if (len as i64) < 0 {
                            return fail(EINVAL);
                        }
                        if len > sbx::MAX_FILE_BYTES {
                            return fail(EFBIG);
                        }
                        match file.set_len(len) {
                            Ok(()) => StubOutcome::Return(0),
                            Err(e) => io_err(e),
                        }
                    }
                    Some(_) => fail(EINVAL),
                }
            }),
        );
    }
    for name in ["fsync", "fsync$NOCANCEL", "fdatasync"] {
        let prior = reg.registered_handler(name);
        let t = table.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, out| {
                let Some(i) = fd_slot(a.args[0] as i32) else {
                    return delegate(&prior, a, mem, out, EBADF);
                };
                match t.lock().unwrap().fds[i].as_ref() {
                    None => fail(EBADF),
                    Some(Fd::File { file, .. }) => match file.sync_all() {
                        Ok(()) => StubOutcome::Return(0),
                        Err(e) => io_err(e),
                    },
                    Some(_) => StubOutcome::Return(0),
                }
            }),
        );
    }
    for name in ["flock", "fchmod", "fchown"] {
        let prior = reg.registered_handler(name);
        let t = table.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, out| {
                let Some(i) = fd_slot(a.args[0] as i32) else {
                    return delegate(&prior, a, mem, out, EBADF);
                };
                if t.lock().unwrap().fds[i].is_some() {
                    StubOutcome::Return(0)
                } else {
                    fail(EBADF)
                }
            }),
        );
    }
    {
        let prior = reg.registered_handler("fcntl");
        let t = table.clone();
        reg.register(
            "fcntl",
            stub_handler(move |a, mem, out| {
                let Some(i) = fd_slot(a.args[0] as i32) else {
                    return delegate(&prior, a, mem, out, EBADF);
                };
                let mut t = t.lock().unwrap();
                let Some(fd) = t.fds[i].as_mut() else {
                    return fail(EBADF);
                };
                let arg = a.args[2];
                match (a.args[1] as i32, fd) {
                    (1, Fd::File { cloexec, .. } | Fd::Dir { cloexec, .. }) => {
                        StubOutcome::Return(u64::from(*cloexec))
                    }
                    (2, Fd::File { cloexec, .. } | Fd::Dir { cloexec, .. }) => {
                        *cloexec = arg & 1 != 0;
                        StubOutcome::Return(0)
                    }
                    (1, _) => StubOutcome::Return(0),
                    (2, _) => StubOutcome::Return(0),
                    (
                        3,
                        Fd::File {
                            read,
                            write,
                            append,
                            nonblock,
                            ..
                        },
                    ) => {
                        let acc = match (*read, *write) {
                            (true, true) => 2,
                            (false, true) => 1,
                            _ => 0,
                        };
                        let mut f = acc;
                        if *append {
                            f |= O_APPEND;
                        }
                        if *nonblock {
                            f |= O_NONBLOCK;
                        }
                        StubOutcome::Return(u64::from(f))
                    }
                    (3, Fd::Null | Fd::Zero) => StubOutcome::Return(2),
                    (3, Fd::Dir { .. }) => StubOutcome::Return(0),
                    (
                        4,
                        Fd::File {
                            append, nonblock, ..
                        },
                    ) => {
                        *append = arg as u32 & O_APPEND != 0;
                        *nonblock = arg as u32 & O_NONBLOCK != 0;
                        StubOutcome::Return(0)
                    }
                    (4, _) => StubOutcome::Return(0),
                    // F_FULLFSYNC
                    (51, Fd::File { file, .. }) => match file.sync_all() {
                        Ok(()) => StubOutcome::Return(0),
                        Err(e) => io_err(e),
                    },
                    // F_RDAHEAD, F_NOCACHE, F_GLOBAL_NOCACHE, F_FULLFSYNC on others
                    (45 | 48 | 55 | 51, _) => StubOutcome::Return(0),
                    // F_GETPATH writes the virtual path only.
                    (50, Fd::File { vpath, .. } | Fd::Dir { vpath, .. }) => {
                        let mut b = vpath.clone().into_bytes();
                        b.push(0);
                        put(mem, arg, &b)
                    }
                    _ => fail(EINVAL),
                }
            }),
        );
    }

    // ---- opendir / readdir / readdir_r / rewinddir / closedir ---------------
    {
        let prior = reg.registered_handler("opendir");
        let (t, st) = (table.clone(), state.clone());
        reg.register(
            "opendir",
            stub_handler(move |a, mem, out| {
                let Ok(raw) = guest_path(mem, a.args[0]) else {
                    return delegate(&prior, a, mem, out, EFAULT);
                };
                if !in_home(&raw) {
                    return delegate(&prior, a, mem, out, ENOENT);
                }
                let mut t = t.lock().unwrap();
                let sb = match sandbox(&st, &mut t) {
                    Ok(s) => s,
                    Err(e) => return fail_null(e),
                };
                let Some(slot) = t.dirs.iter().position(Option::is_none) else {
                    return fail_null(EMFILE);
                };
                let listing = match sb.readdir(&raw) {
                    Ok(l) => l,
                    Err(e) => return fail_null(e),
                };
                let dirent = match t.spare_dirents.pop() {
                    Some(d) => d,
                    None => match mem.allocate_scratch(DIRENT_SIZE) {
                        Some(d) => d,
                        None => return fail_null(12),
                    },
                };
                let mut entries = vec![(".".to_owned(), Kind::Dir), ("..".to_owned(), Kind::Dir)];
                entries.extend(listing);
                t.dirs[slot] = Some(DirStream {
                    entries,
                    pos: 0,
                    dirent,
                });
                StubOutcome::Return(FIRST_DIR + slot as u64)
            }),
        );
    }
    fn write_dirent(mem: &mut GuestMemory, addr: u64, ino: u64, name: &str, kind: Kind) -> bool {
        let mut b = vec![0u8; DIRENT_SIZE as usize];
        b[0..8].copy_from_slice(&ino.to_le_bytes());
        b[16..18].copy_from_slice(&(DIRENT_SIZE as u16).to_le_bytes());
        b[18..20].copy_from_slice(&(name.len() as u16).to_le_bytes());
        b[20] = if kind == Kind::Dir { 4 } else { 8 };
        b[21..21 + name.len()].copy_from_slice(name.as_bytes());
        mem.write_bytes(addr, &b).is_ok()
    }
    {
        let prior = reg.registered_handler("readdir");
        let t = table.clone();
        reg.register(
            "readdir",
            stub_handler(move |a, mem, out| {
                let Some(i) = dir_slot(a.args[0]) else {
                    return delegate(&prior, a, mem, out, EBADF);
                };
                let mut t = t.lock().unwrap();
                let Some(d) = t.dirs[i].as_mut() else {
                    return fail_null(EBADF);
                };
                let Some((name, kind)) = d.entries.get(d.pos).cloned() else {
                    return StubOutcome::Return(0); // end of stream, errno untouched
                };
                d.pos += 1;
                let (addr, ino) = (d.dirent, d.pos as u64 + 16);
                if !write_dirent(mem, addr, ino, &name, kind) {
                    return fail_null(EFAULT);
                }
                StubOutcome::Return(addr)
            }),
        );
        let prior = reg.registered_handler("readdir_r");
        let t = table.clone();
        reg.register(
            "readdir_r",
            stub_handler(move |a, mem, out| {
                let Some(i) = dir_slot(a.args[0]) else {
                    return delegate(&prior, a, mem, out, EBADF);
                };
                let mut t = t.lock().unwrap();
                let Some(d) = t.dirs[i].as_mut() else {
                    return StubOutcome::Return(u64::from(EBADF));
                };
                let (entry, result) = (a.args[1], a.args[2]);
                let next = d.entries.get(d.pos).cloned();
                let ok = match next {
                    Some((name, kind)) => {
                        d.pos += 1;
                        write_dirent(mem, entry, d.pos as u64 + 16, &name, kind)
                            && mem.write_bytes(result, &entry.to_le_bytes()).is_ok()
                    }
                    None => mem.write_bytes(result, &0u64.to_le_bytes()).is_ok(),
                };
                StubOutcome::Return(if ok { 0 } else { u64::from(EFAULT) })
            }),
        );
        let prior = reg.registered_handler("rewinddir");
        let t = table.clone();
        reg.register(
            "rewinddir",
            stub_handler(move |a, mem, out| {
                let Some(i) = dir_slot(a.args[0]) else {
                    return delegate(&prior, a, mem, out, EBADF);
                };
                if let Some(d) = t.lock().unwrap().dirs[i].as_mut() {
                    d.pos = 0;
                }
                StubOutcome::Return(0)
            }),
        );
        let prior = reg.registered_handler("closedir");
        let t = table.clone();
        reg.register(
            "closedir",
            stub_handler(move |a, mem, out| {
                let Some(i) = dir_slot(a.args[0]) else {
                    return delegate(&prior, a, mem, out, EBADF);
                };
                let mut t = t.lock().unwrap();
                match t.dirs[i].take() {
                    Some(d) => {
                        t.spare_dirents.push(d.dirent);
                        StubOutcome::Return(0)
                    }
                    None => fail(EBADF),
                }
            }),
        );
    }
}

/// Pointer-returning calls signal failure with NULL + errno.
fn fail_null(errno: u32) -> StubOutcome {
    StubOutcome::ReturnWithErrno { value: 0, errno }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AppContainer;
    use std::collections::BTreeMap;
    use std::os::unix::fs::symlink;

    struct Env {
        reg: StubRegistry,
        mem: GuestMemory,
        root: std::path::PathBuf,
        outside: std::path::PathBuf,
    }
    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.root.parent().unwrap());
        }
    }

    fn env(tag: &str) -> Env {
        let base = std::env::temp_dir().join(format!("wg-pfio-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("app");
        std::fs::create_dir_all(&root).unwrap();
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"top-secret").unwrap();
        let mut fw = FrameworkState::new();
        fw.container = Some(AppContainer {
            landscape: false,
            hidden: false,
            id: "t".into(),
            root: root.clone(),
            files: BTreeMap::from([("b.bin".into(), Arc::new(b"bundle".to_vec()))]),
        });
        let st = Arc::new(Mutex::new(fw));
        let mut reg = StubRegistry::new();
        let d = crate::posix_bundle_io::install(&mut reg, st.clone());
        let close = d.wrap_close(reg.registered_handler("close"));
        reg.register("close", close);
        install(&mut reg, st);
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x10000);
        Env {
            reg,
            mem,
            root,
            outside,
        }
    }

    impl Env {
        fn c(&mut self, sym: &str, a: [u64; 4]) -> StubOutcome {
            self.reg
                .dispatch(
                    sym,
                    [a[0], a[1], a[2], a[3], 0, 0, 0, 0],
                    0,
                    0,
                    0,
                    &mut self.mem,
                )
                .unwrap()
        }
        fn path(&mut self, slot: u64, p: &str) -> u64 {
            let at = 0x1000 + slot * 0x400;
            let mut b = p.as_bytes().to_vec();
            b.push(0);
            self.mem.write_bytes(at, &b).unwrap();
            at
        }
        fn open(&mut self, p: &str, flags: u32) -> StubOutcome {
            let a = self.path(0, p);
            self.c("open", [a, u64::from(flags), 0o644, 0])
        }
        fn fd(&mut self, p: &str, flags: u32) -> u64 {
            match self.open(p, flags) {
                StubOutcome::Return(fd) => fd,
                o => panic!("open {p}: {o:?}"),
            }
        }
        fn write(&mut self, fd: u64, data: &[u8]) -> StubOutcome {
            self.mem.write_bytes(0x8000, data).unwrap();
            self.c("write", [fd, 0x8000, data.len() as u64, 0])
        }
        fn read(&mut self, fd: u64, n: u64) -> Vec<u8> {
            let StubOutcome::Return(got) = self.c("read", [fd, 0x9000, n, 0]) else {
                panic!()
            };
            self.mem.read_bytes(0x9000, got as usize).unwrap()
        }
    }

    const RW_C: u32 = 2 | O_CREAT;

    #[test]
    fn create_write_seek_read_append_trunc_fsync_fstat() {
        let mut e = env("rw");
        let fd = e.fd("/home/Documents/a.txt", RW_C);
        assert!(fd >= FIRST_FD as u64);
        assert_eq!(e.write(fd, b"hello world"), StubOutcome::Return(11));
        assert_eq!(e.c("fsync", [fd, 0, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("fcntl", [fd, 51, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("lseek", [fd, 6, 0, 0]), StubOutcome::Return(6));
        assert_eq!(e.read(fd, 100), b"world");
        assert_eq!(
            e.c("lseek", [fd, (-5i64) as u64, 2, 0]),
            StubOutcome::Return(6)
        );
        assert_eq!(e.c("lseek", [fd, (-99i64) as u64, 1, 0]), fail(EINVAL));
        assert_eq!(e.c("fstat", [fd, 0xa000, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.mem.read_u64(0xa000 + 96).unwrap(), 11);
        assert_eq!(e.c("ftruncate", [fd, 5, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("fstat", [fd, 0xa000, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.mem.read_u64(0xa000 + 96).unwrap(), 5);
        assert_eq!(
            e.c("ftruncate", [fd, sbx::MAX_FILE_BYTES + 1, 0, 0]),
            fail(EFBIG)
        );
        assert_eq!(e.c("ftruncate", [fd, (-1i64) as u64, 0, 0]), fail(EINVAL));
        // pwrite/pread do not move the offset.
        e.mem.write_bytes(0x8000, b"XY").unwrap();
        assert_eq!(e.c("pwrite", [fd, 0x8000, 2, 1]), StubOutcome::Return(2));
        assert_eq!(e.c("pread", [fd, 0x9000, 5, 0]), StubOutcome::Return(5));
        assert_eq!(e.mem.read_bytes(0x9000, 5).unwrap(), b"hXYlo");
        assert_eq!(e.c("close", [fd, 0, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("close", [fd, 0, 0, 0]), fail(EBADF));
        assert_eq!(e.write(fd, b"x"), fail(EBADF));
        // O_APPEND ignores the seek position.
        let fd = e.fd("/home/Documents/a.txt", 1 | O_APPEND);
        assert_eq!(e.c("lseek", [fd, 0, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.write(fd, b"++"), StubOutcome::Return(2));
        e.c("close", [fd, 0, 0, 0]);
        assert_eq!(
            std::fs::read(e.root.join("Documents/a.txt")).unwrap(),
            b"hXYlo++"
        );
        // O_TRUNC and O_EXCL.
        let fd = e.fd("/home/Documents/a.txt", 2 | O_TRUNC);
        assert_eq!(std::fs::read(e.root.join("Documents/a.txt")).unwrap(), b"");
        e.c("close", [fd, 0, 0, 0]);
        assert_eq!(
            e.open("/home/Documents/a.txt", 2 | O_CREAT | O_EXCL),
            fail(EEXIST)
        );
        assert_eq!(e.open("/home/Documents/zz", 2), fail(ENOENT));
        assert_eq!(e.open("/home/Documents/a.txt", 3), fail(EINVAL));
        assert_eq!(e.open("/home/Documents/a.txt", 0x4000_0000), fail(EINVAL));
    }

    #[test]
    fn read_only_descriptor_rejects_write_and_vice_versa() {
        let mut e = env("ro");
        let fd = e.fd("/home/tmp/f", RW_C);
        e.write(fd, b"abc");
        e.c("close", [fd, 0, 0, 0]);
        let ro = e.fd("/home/tmp/f", 0);
        assert_eq!(e.write(ro, b"x"), fail(EBADF));
        assert_eq!(e.c("ftruncate", [ro, 0, 0, 0]), fail(EINVAL));
        assert_eq!(e.read(ro, 10), b"abc");
        let wo = e.fd("/home/tmp/f", 1);
        assert_eq!(e.c("read", [wo, 0x9000, 1, 0]), fail(EBADF));
        assert_eq!(e.c("fcntl", [wo, 3, 0, 0]), StubOutcome::Return(1));
        assert_eq!(e.c("fcntl", [ro, 3, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("write", [wo, 0xdead_0000, 3, 0]), fail(EFAULT));
    }

    #[test]
    fn namespace_ops_mkdir_rename_unlink_stat_readdir() {
        let mut e = env("ns");
        let d = e.path(6, "/home/Documents/sub");
        assert_eq!(e.c("mkdir", [d, 0o755, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("mkdir", [d, 0o755, 0, 0]), fail(EEXIST));
        let fd = e.fd("/home/Documents/sub/one", RW_C);
        e.write(fd, b"12345");
        e.c("close", [fd, 0, 0, 0]);
        let from = e.path(1, "/home/Documents/sub/one");
        let to = e.path(2, "/home/Documents/sub/two");
        assert_eq!(e.c("rename", [from, to, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("stat", [from, 0xa000, 0, 0]), fail(ENOENT));
        assert_eq!(
            e.c("lstat$INODE64", [to, 0xa000, 0, 0]),
            StubOutcome::Return(0)
        );
        assert_eq!(e.mem.read_u64(0xa000 + 96).unwrap(), 5);
        let mode = u16::from_le_bytes(e.mem.read_bytes(0xa004, 2).unwrap().try_into().unwrap());
        assert_eq!(mode & 0o170000, 0o100000);
        assert_eq!(e.c("access", [to, 6, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("access", [to, 1, 0, 0]), fail(EACCES));
        assert_eq!(e.c("truncate", [to, 2, 0, 0]), StubOutcome::Return(0));
        assert_eq!(
            std::fs::read(e.root.join("Documents/sub/two")).unwrap(),
            b"12"
        );
        // opendir / readdir
        let dh = match e.c("opendir", [d, 0, 0, 0]) {
            StubOutcome::Return(h) => h,
            o => panic!("{o:?}"),
        };
        let mut names = vec![];
        loop {
            match e.c("readdir", [dh, 0, 0, 0]) {
                StubOutcome::Return(0) => break,
                StubOutcome::Return(p) => {
                    let n = u16::from_le_bytes(
                        e.mem.read_bytes(p + 18, 2).unwrap().try_into().unwrap(),
                    ) as usize;
                    let ty = e.mem.read_bytes(p + 20, 1).unwrap()[0];
                    names.push((
                        String::from_utf8(e.mem.read_bytes(p + 21, n).unwrap()).unwrap(),
                        ty,
                    ));
                }
                o => panic!("{o:?}"),
            }
        }
        assert_eq!(
            names,
            vec![(".".into(), 4), ("..".into(), 4), ("two".into(), 8)]
        );
        assert_eq!(e.c("rewinddir", [dh, 0, 0, 0]), StubOutcome::Return(0));
        assert!(matches!(e.c("readdir", [dh, 0, 0, 0]), StubOutcome::Return(p) if p != 0));
        assert_eq!(e.c("closedir", [dh, 0, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("closedir", [dh, 0, 0, 0]), fail(EBADF));
        // errors
        assert_eq!(e.c("rmdir", [d, 0, 0, 0]), fail(66));
        assert_eq!(e.c("unlink", [to, 0, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("unlink", [to, 0, 0, 0]), fail(ENOENT));
        assert_eq!(e.c("unlink", [d, 0, 0, 0]), fail(1));
        assert_eq!(e.c("rmdir", [d, 0, 0, 0]), StubOutcome::Return(0));
        let docs = e.path(3, "/home/Documents");
        assert_eq!(e.c("rmdir", [docs, 0, 0, 0]), fail(1));
        let nf = e.path(3, "/home/Documents/none");
        assert!(matches!(
            e.c("opendir", [nf, 0, 0, 0]),
            StubOutcome::ReturnWithErrno {
                value: 0,
                errno: ENOENT
            }
        ));
        // rename across the sandbox boundary is refused.
        let outside = e.path(4, "/tmp/elsewhere");
        let src = e.path(5, "/home/tmp/x");
        assert_eq!(e.c("rename", [src, outside, 0, 0]), fail(EXDEV));
        // O_DIRECTORY open + fstat gives a directory.
        let fd = e.fd("/home/Documents", O_DIRECTORY);
        e.c("fstat", [fd, 0xa000, 0, 0]);
        let mode = u16::from_le_bytes(e.mem.read_bytes(0xa004, 2).unwrap().try_into().unwrap());
        assert_eq!(mode & 0o170000, 0o040000);
        assert_eq!(e.c("read", [fd, 0x9000, 1, 0]), fail(EISDIR));
        assert_eq!(e.open("/home/Documents", 1), fail(EISDIR));
        assert_eq!(e.open("/home/Documents/sub", O_DIRECTORY), fail(ENOENT));
    }

    #[test]
    fn dev_null_and_zero() {
        let mut e = env("dev");
        let n = e.fd("/dev/null", 2);
        let z = e.fd("/dev/zero", 0);
        assert_eq!(e.write(n, b"discard"), StubOutcome::Return(7));
        assert_eq!(e.read(n, 10), Vec::<u8>::new());
        e.mem.write_bytes(0x9000, &[0xff; 64]).unwrap();
        assert_eq!(e.read(z, 64), vec![0u8; 64]);
        assert_eq!(e.write(z, b"x"), StubOutcome::Return(1));
        e.mem.map_region(0x40_0000, 0x20_0000);
        assert_eq!(
            e.c("read", [z, 0x40_0000, 1 << 30, 0]),
            StubOutcome::Return(MAX_ZERO)
        );
        assert_eq!(e.c("lseek", [z, 100, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("fstat", [n, 0xa000, 0, 0]), StubOutcome::Return(0));
        let mode = u16::from_le_bytes(e.mem.read_bytes(0xa004, 2).unwrap().try_into().unwrap());
        assert_eq!(mode & 0o170000, 0o020000);
        let p = e.path(1, "/dev/zero");
        assert_eq!(e.c("stat", [p, 0xa000, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("access", [p, 6, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.open("/dev/null", 2 | O_CREAT | O_EXCL), fail(EEXIST));
        assert_eq!(e.c("close", [n, 0, 0, 0]), StubOutcome::Return(0));
        // Other /dev nodes are not served.
        assert_eq!(e.open("/dev/mem", 0), fail(ENOENT));
        assert_eq!(e.open("/dev/tty", 0), fail(ENOENT));
        assert_eq!(e.open("/dev/null/x", 0), fail(ENOENT));
    }

    #[test]
    fn traversal_and_symlink_escapes_are_blocked_end_to_end() {
        let mut e = env("esc");
        let fd = e.fd("/home/tmp/init", RW_C); // materialise the skeleton first
        e.c("close", [fd, 0, 0, 0]);
        std::os::unix::fs::symlink(&e.outside, e.root.join("Documents/dirlink")).unwrap();
        std::os::unix::fs::symlink(e.outside.join("secret"), e.root.join("Documents/filelink"))
            .unwrap();
        std::fs::write(e.root.join("hostfile"), b"app-private").unwrap();
        for p in [
            "/home/Documents/../hostfile",
            "/home/Documents/../../outside/secret",
            "/home/../outside/secret",
            "/home/Documents/dirlink/secret",
            "/home/Documents/filelink",
            "/home/hostfile",
            "/home//Documents/x",
        ] {
            for flags in [0u32, 2, RW_C | O_TRUNC] {
                match e.open(p, flags) {
                    StubOutcome::ReturnWithErrno {
                        value: u64::MAX,
                        errno,
                    } => {
                        assert!(matches!(errno, 2 | 13 | 62), "{p}: errno {errno}");
                    }
                    o => panic!("{p} flags {flags:#x} escaped: {o:?}"),
                }
            }
            let a = e.path(1, p);
            assert!(
                matches!(
                    e.c("stat", [a, 0xa000, 0, 0]),
                    StubOutcome::ReturnWithErrno { .. }
                ),
                "{p}"
            );
            if !p.ends_with("filelink") {
                assert!(
                    matches!(
                        e.c("unlink", [a, 0, 0, 0]),
                        StubOutcome::ReturnWithErrno { .. }
                    ),
                    "{p}"
                );
            }
            assert!(
                matches!(
                    e.c("truncate", [a, 0, 0, 0]),
                    StubOutcome::ReturnWithErrno { .. }
                ),
                "{p}"
            );
            assert!(
                matches!(
                    e.c("mkdir", [a, 0, 0, 0]),
                    StubOutcome::ReturnWithErrno { .. }
                ),
                "{p}"
            );
            let b = e.path(2, "/home/tmp/dst");
            assert!(
                matches!(
                    e.c("rename", [a, b, 0, 0]),
                    StubOutcome::ReturnWithErrno { .. }
                ),
                "{p}"
            );
            assert!(
                matches!(
                    e.c("rename", [b, a, 0, 0]),
                    StubOutcome::ReturnWithErrno { .. }
                ),
                "{p}"
            );
        }
        // Unlinking a planted link removes only the link, never its target.
        let fl = e.path(1, "/home/Documents/filelink");
        assert_eq!(e.c("unlink", [fl, 0, 0, 0]), StubOutcome::Return(0));
        assert_eq!(
            std::fs::read(e.outside.join("secret")).unwrap(),
            b"top-secret"
        );
        assert_eq!(
            std::fs::read(e.root.join("hostfile")).unwrap(),
            b"app-private"
        );
        assert!(!e.root.join("tmp/dst").exists());
        let dl = e.path(1, "/home/Documents/dirlink");
        assert!(matches!(
            e.c("opendir", [dl, 0, 0, 0]),
            StubOutcome::ReturnWithErrno { value: 0, .. }
        ));
        // The guest can read a legit fd, nothing leaks via /home listing.
        let h = e.path(1, "/home");
        let r = e.c("opendir", [h, 0, 0, 0]);
        assert!(matches!(r, StubOutcome::Return(p) if p != 0), "{r:?}");
    }

    #[test]
    fn symlinked_top_level_directory_is_refused() {
        let mut e = env("topsym");
        symlink(&e.outside, e.root.join("Documents")).unwrap();
        assert_eq!(e.open("/home/Documents/secret", 0), fail(EACCES));
        assert_eq!(e.open("/home/tmp/x", RW_C), fail(EACCES));
        assert!(!e.outside.join("x").exists());
    }

    #[test]
    fn coexists_with_bundle_files_and_descriptor_ranges() {
        let mut e = env("co");
        let b = e.path(1, "/app/b.bin");
        let StubOutcome::Return(bfd) = e.c("open", [b, 0, 0, 0]) else {
            panic!()
        };
        let fd = e.fd("/home/tmp/f", RW_C);
        assert_ne!(bfd, fd);
        assert_eq!(e.read(bfd, 3), b"bun");
        // Bundle stays read-only; non-sandbox writes are not enabled.
        let b = e.path(1, "/app/new");
        assert_eq!(e.c("open", [b, u64::from(RW_C), 0, 0]), fail(30));
        assert_eq!(e.c("close", [bfd, 0, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("close", [fd, 0, 0, 0]), StubOutcome::Return(0));
        assert_eq!(e.c("close", [FIRST_FD as u64 + 5, 0, 0, 0]), fail(EBADF));
    }

    #[test]
    fn descriptor_table_is_bounded_and_reusable() {
        let mut e = env("emfile");
        for i in 0..FD_COUNT {
            assert_eq!(e.fd("/dev/null", 0), FIRST_FD as u64 + i as u64);
        }
        assert_eq!(e.open("/dev/null", 0), fail(EMFILE));
        e.c("close", [FIRST_FD as u64 + 3, 0, 0, 0]);
        assert_eq!(e.fd("/home/tmp/new", RW_C), FIRST_FD as u64 + 3);
    }

    #[test]
    fn size_cap_and_no_container() {
        let mut e = env("cap");
        let fd = e.fd("/home/tmp/big", RW_C);
        assert_eq!(
            e.c("lseek", [fd, sbx::MAX_FILE_BYTES - 1, 0, 0]),
            StubOutcome::Return(sbx::MAX_FILE_BYTES - 1)
        );
        assert_eq!(e.write(fd, b"xx"), fail(EFBIG));
        // No container: /home is ENOENT, never a host path.
        let mut reg = StubRegistry::new();
        install(&mut reg, Arc::new(Mutex::new(FrameworkState::new())));
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 0x1000);
        m.write_bytes(0x1000, b"/home/Documents/x\0").unwrap();
        assert_eq!(
            reg.dispatch(
                "open",
                [0x1000, u64::from(RW_C), 0, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut m
            )
            .unwrap(),
            fail(ENOENT)
        );
    }
}
