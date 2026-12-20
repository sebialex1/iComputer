//! Per-app POSIX file sandbox rooted at the app's host data directory.
//!
//! Guest paths are virtual: `/home/{Documents,Library,tmp}/...`. Nothing the
//! guest supplies is ever joined to the host root without validation:
//! * only `/home` and the three approved top-level directories exist;
//! * `.`, `..`, empty, `\0` and over-long components are rejected;
//! * every directory component below the root is checked with
//!   `symlink_metadata` and a symlink anywhere on the path is refused, and the
//!   final component is opened with `O_NOFOLLOW`;
//! * only regular files and directories are ever opened;
//! * reserved `.wineglass-*` names (atomic-save temp files) are refused.
//! The guest has no symlink/link primitive, so planted links can only come
//! from outside the sandbox; they are still never followed. The check-then-use
//! window is not closed against a concurrent *host-side* attacker.
//!
//! All errors are Darwin errno values so callers can hand them to the guest.
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

pub const ENOENT: u32 = 2;
pub const EIO: u32 = 5;
pub const EACCES: u32 = 13;
pub const EEXIST: u32 = 17;
pub const ENOTDIR: u32 = 20;
pub const EISDIR: u32 = 21;
pub const EINVAL: u32 = 22;
pub const EFBIG: u32 = 27;
pub const ENOSPC: u32 = 28;
pub const EROFS: u32 = 30;
pub const ENAMETOOLONG: u32 = 63;
pub const ELOOP: u32 = 62;
pub const ENOTEMPTY: u32 = 66;
pub const EPERM: u32 = 1;

/// Largest regular file the guest may grow (write / ftruncate).
pub const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_COMPONENT: usize = 255;
const TOP: [&str; 3] = ["Documents", "Library", "tmp"];

pub type Result<T> = std::result::Result<T, u32>;

/// Translate a host (Linux/Android) error into the Darwin errno namespace.
pub fn darwin_errno(e: &io::Error) -> u32 {
    match e.raw_os_error() {
        Some(1) => EPERM,
        Some(2) => ENOENT,
        Some(5) => EIO,
        Some(9) => 9,
        Some(12) => 12,
        Some(13) => EACCES,
        Some(17) => EEXIST,
        Some(18) => 18,
        Some(20) => ENOTDIR,
        Some(21) => EISDIR,
        Some(22) => EINVAL,
        Some(24) => 24,
        Some(27) => EFBIG,
        Some(28) => ENOSPC,
        Some(30) => EROFS,
        Some(36) => ENAMETOOLONG,
        Some(39) => ENOTEMPTY,
        Some(40) => ELOOP,
        Some(_) => EIO,
        None => match e.kind() {
            io::ErrorKind::NotFound => ENOENT,
            io::ErrorKind::PermissionDenied => EACCES,
            io::ErrorKind::AlreadyExists => EEXIST,
            io::ErrorKind::InvalidInput => EINVAL,
            _ => EIO,
        },
    }
}

fn host(e: io::Error) -> u32 {
    darwin_errno(&e)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
}

#[derive(Clone, Copy, Debug)]
pub struct Meta {
    pub kind: Kind,
    pub size: u64,
    pub ino: u64,
    pub mtime: i64,
    pub mtime_nsec: i64,
}

impl Meta {
    fn from(m: &fs::Metadata) -> Option<Self> {
        let kind = if m.is_dir() {
            Kind::Dir
        } else if m.is_file() {
            Kind::File
        } else {
            return None;
        };
        Some(Self {
            kind,
            size: if kind == Kind::Dir { 0 } else { m.len() },
            ino: m.ino(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OpenOpts {
    pub read: bool,
    pub write: bool,
    pub create: bool,
    pub excl: bool,
    pub trunc: bool,
    pub append: bool,
    pub must_be_dir: bool,
}

pub enum Opened {
    File(File),
    Dir,
}

/// A validated location. `host == None` is the virtual `/home` directory.
#[derive(Debug)]
struct Resolved {
    host: Option<PathBuf>,
    /// Number of components below `/home` (0 = /home, 1 = a top directory).
    depth: usize,
}

#[derive(Clone, Debug)]
pub struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    /// Create (if needed) the approved directory skeleton under `root`.
    pub fn new(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        for d in [
            "Documents",
            "Library",
            "Library/Preferences",
            "Library/Caches",
            "Library/Application Support",
            "tmp",
        ] {
            let p = root.join(d);
            match fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(io::ErrorKind::PermissionDenied.into()),
                Err(_) => fs::create_dir_all(&p)?,
            }
        }
        Ok(Self { root })
    }

    fn resolve(&self, vpath: &str) -> Result<Resolved> {
        if vpath.contains('\0') {
            return Err(EINVAL);
        }
        let rest = vpath.strip_prefix("/home").ok_or(ENOENT)?;
        let rest = match rest {
            "" | "/" => {
                return Ok(Resolved {
                    host: None,
                    depth: 0,
                })
            }
            r => r.strip_prefix('/').ok_or(ENOENT)?,
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let parts: Vec<&str> = rest.split('/').collect();
        let mut host = self.root.clone();
        for (i, part) in parts.iter().enumerate() {
            if matches!(*part, "" | "." | "..") || part.contains('\\') {
                return Err(EACCES);
            }
            if part.len() > MAX_COMPONENT {
                return Err(ENAMETOOLONG);
            }
            if part
                .get(..11)
                .is_some_and(|p| p.eq_ignore_ascii_case(".wineglass-"))
            {
                return Err(EACCES);
            }
            if i == 0 && !TOP.contains(part) {
                return Err(ENOENT);
            }
            host.push(part);
            // Every ancestor must be a real (non-symlink) directory.
            if i + 1 < parts.len() {
                let m = fs::symlink_metadata(&host).map_err(host_err)?;
                if m.file_type().is_symlink() {
                    return Err(ELOOP);
                }
                if !m.is_dir() {
                    return Err(ENOTDIR);
                }
            }
        }
        Ok(Resolved {
            host: Some(host),
            depth: parts.len(),
        })
    }

    pub fn stat(&self, vpath: &str) -> Result<Meta> {
        let r = self.resolve(vpath)?;
        let Some(p) = r.host else {
            return Ok(Meta {
                kind: Kind::Dir,
                size: 0,
                ino: 1,
                mtime: 0,
                mtime_nsec: 0,
            });
        };
        let m = fs::symlink_metadata(&p).map_err(host_err)?;
        if m.file_type().is_symlink() {
            return Err(ELOOP);
        }
        Meta::from(&m).ok_or(EACCES)
    }

    pub fn open(&self, vpath: &str, o: OpenOpts) -> Result<Opened> {
        let r = self.resolve(vpath)?;
        let Some(p) = r.host else {
            return if o.write || o.create || o.trunc {
                Err(EISDIR)
            } else {
                Ok(Opened::Dir)
            };
        };
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => return Err(ELOOP),
            Ok(m) if m.is_dir() => {
                return if o.write || o.trunc || (o.create && o.excl) {
                    Err(if o.create && o.excl { EEXIST } else { EISDIR })
                } else {
                    Ok(Opened::Dir)
                };
            }
            Ok(m) if !m.is_file() => return Err(EACCES),
            Ok(_) => {
                if o.create && o.excl {
                    return Err(EEXIST);
                }
                if o.must_be_dir {
                    return Err(ENOTDIR);
                }
            }
            Err(e) => {
                if !(o.create && e.kind() == io::ErrorKind::NotFound) {
                    return Err(host(e));
                }
                if o.must_be_dir {
                    return Err(ENOTDIR);
                }
                if r.depth < 2 {
                    return Err(EACCES);
                }
            }
        }
        let mut oo = OpenOptions::new();
        oo.read(o.read || !o.write)
            .write(o.write)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .mode(0o600);
        if o.create {
            if o.excl {
                oo.create_new(true);
            } else {
                oo.create(true);
            }
        }
        if o.write && o.append {
            oo.append(true);
        }
        let f = oo.open(&p).map_err(host)?;
        // Re-check what we actually opened (guards a swap after the stat).
        let m = f.metadata().map_err(host)?;
        if !m.is_file() {
            return Err(EACCES);
        }
        // std rejects append+truncate, so truncate explicitly after validation.
        if o.write && o.trunc {
            f.set_len(0).map_err(host)?;
        }
        Ok(Opened::File(f))
    }

    pub fn mkdir(&self, vpath: &str) -> Result<()> {
        let r = self.resolve(vpath)?;
        match r.host {
            Some(p) if r.depth >= 2 => fs::create_dir(&p).map_err(host),
            Some(_) | None => Err(EEXIST),
        }
    }

    pub fn rmdir(&self, vpath: &str) -> Result<()> {
        let r = self.resolve(vpath)?;
        match r.host {
            Some(p) if r.depth >= 2 => {
                if fs::symlink_metadata(&p)
                    .map_err(host)?
                    .file_type()
                    .is_symlink()
                {
                    return Err(ENOTDIR);
                }
                fs::remove_dir(&p).map_err(host)
            }
            _ => Err(EPERM),
        }
    }

    pub fn unlink(&self, vpath: &str) -> Result<()> {
        let r = self.resolve(vpath)?;
        let Some(p) = r.host else { return Err(EPERM) };
        let m = fs::symlink_metadata(&p).map_err(host_err)?;
        if m.is_dir() {
            return Err(EPERM);
        }
        // Removing a planted symlink only removes the link itself.
        fs::remove_file(&p).map_err(host)
    }

    pub fn rename(&self, from: &str, to: &str) -> Result<()> {
        let (a, b) = (self.resolve(from)?, self.resolve(to)?);
        let (Some(pa), Some(pb)) = (a.host, b.host) else {
            return Err(EACCES);
        };
        if a.depth < 2 || b.depth < 2 {
            return Err(EACCES);
        }
        if fs::symlink_metadata(&pa)
            .map_err(host_err)?
            .file_type()
            .is_symlink()
        {
            return Err(ELOOP);
        }
        if let Ok(m) = fs::symlink_metadata(&pb) {
            if m.file_type().is_symlink() {
                return Err(ELOOP);
            }
        }
        fs::rename(&pa, &pb).map_err(host)
    }

    pub fn truncate(&self, vpath: &str, len: u64) -> Result<()> {
        if len > MAX_FILE_BYTES {
            return Err(EFBIG);
        }
        match self.open(
            vpath,
            OpenOpts {
                write: true,
                ..Default::default()
            },
        )? {
            Opened::File(f) => f.set_len(len).map_err(host),
            Opened::Dir => Err(EISDIR),
        }
    }

    /// Entries of a directory (no `.`/`..`), skipping symlinks, specials and
    /// reserved temp names. Sorted for determinism.
    pub fn readdir(&self, vpath: &str) -> Result<Vec<(String, Kind)>> {
        let r = self.resolve(vpath)?;
        let Some(p) = r.host else {
            return Ok(TOP.iter().map(|n| ((*n).to_owned(), Kind::Dir)).collect());
        };
        let m = fs::symlink_metadata(&p).map_err(host_err)?;
        if m.file_type().is_symlink() {
            return Err(ELOOP);
        }
        if !m.is_dir() {
            return Err(ENOTDIR);
        }
        let mut out = Vec::new();
        for e in fs::read_dir(&p).map_err(host)? {
            let e = e.map_err(host)?;
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            if name
                .get(..11)
                .is_some_and(|p| p.eq_ignore_ascii_case(".wineglass-"))
            {
                continue;
            }
            let Ok(ft) = e.file_type() else { continue };
            let kind = if ft.is_dir() {
                Kind::Dir
            } else if ft.is_file() {
                Kind::File
            } else {
                continue;
            };
            out.push((name, kind));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    pub fn exists_kind(&self, vpath: &str) -> Result<Kind> {
        self.stat(vpath).map(|m| m.kind)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

fn host_err(e: io::Error) -> u32 {
    darwin_errno(&e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::fs::{symlink, FileExt};

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("wg-sbx-{tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Tmp(p)
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn rw() -> OpenOpts {
        OpenOpts {
            read: true,
            write: true,
            create: true,
            ..Default::default()
        }
    }
    fn file(o: Opened) -> File {
        match o {
            Opened::File(f) => f,
            Opened::Dir => panic!("dir"),
        }
    }

    #[test]
    fn create_write_read_append_trunc_excl() {
        let t = Tmp::new("rw");
        let s = Sandbox::new(t.0.join("app")).unwrap();
        let f = file(s.open("/home/Documents/a.txt", rw()).unwrap());
        f.write_at(b"hello", 0).unwrap();
        assert_eq!(s.stat("/home/Documents/a.txt").unwrap().size, 5);
        assert_eq!(
            s.open(
                "/home/Documents/a.txt",
                OpenOpts {
                    create: true,
                    excl: true,
                    write: true,
                    ..Default::default()
                }
            )
            .err(),
            Some(EEXIST)
        );
        let mut f = file(
            s.open(
                "/home/Documents/a.txt",
                OpenOpts {
                    write: true,
                    append: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        f.write_all(b"!").unwrap();
        let mut g = file(
            s.open(
                "/home/Documents/a.txt",
                OpenOpts {
                    read: true,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let mut v = String::new();
        g.read_to_string(&mut v).unwrap();
        assert_eq!(v, "hello!");
        s.open(
            "/home/Documents/a.txt",
            OpenOpts {
                write: true,
                trunc: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s.stat("/home/Documents/a.txt").unwrap().size, 0);
        assert_eq!(
            s.open(
                "/home/Documents/nope",
                OpenOpts {
                    read: true,
                    ..Default::default()
                }
            )
            .err(),
            Some(ENOENT)
        );
        s.truncate("/home/Documents/a.txt", 10).unwrap();
        assert_eq!(s.stat("/home/Documents/a.txt").unwrap().size, 10);
        assert_eq!(
            s.truncate("/home/Documents/a.txt", MAX_FILE_BYTES + 1),
            Err(EFBIG)
        );
    }

    #[test]
    fn dirs_rename_unlink_readdir() {
        let t = Tmp::new("dirs");
        let s = Sandbox::new(t.0.join("app")).unwrap();
        s.mkdir("/home/Documents/d").unwrap();
        assert_eq!(s.mkdir("/home/Documents/d"), Err(EEXIST));
        assert_eq!(s.mkdir("/home/Documents/x/y"), Err(ENOENT));
        s.open("/home/Documents/d/f", rw()).unwrap();
        s.rename("/home/Documents/d/f", "/home/tmp/g").unwrap();
        assert_eq!(s.stat("/home/Documents/d/f").err(), Some(ENOENT));
        assert_eq!(
            s.readdir("/home/tmp").unwrap(),
            vec![("g".into(), Kind::File)]
        );
        assert_eq!(s.readdir("/home").unwrap().len(), 3);
        s.mkdir("/home/Documents/d/e").unwrap();
        assert_eq!(s.rmdir("/home/Documents/d"), Err(ENOTEMPTY));
        s.rmdir("/home/Documents/d/e").unwrap();
        s.rmdir("/home/Documents/d").unwrap();
        assert_eq!(s.unlink("/home/tmp"), Err(EPERM));
        s.mkdir("/home/tmp/dd").unwrap();
        assert_eq!(s.unlink("/home/tmp/dd"), Err(EPERM));
        s.unlink("/home/tmp/g").unwrap();
        assert_eq!(s.unlink("/home/tmp/g"), Err(ENOENT));
        assert_eq!(s.rmdir("/home/Documents"), Err(EPERM));
        assert_eq!(s.rename("/home/Documents", "/home/zzz"), Err(ENOENT));
        assert_eq!(s.rename("/home/Documents", "/home/tmp/x"), Err(EACCES));
        assert_eq!(s.open("/home/new", rw()).err(), Some(ENOENT));
        assert_eq!(
            s.open(
                "/home/Documents",
                OpenOpts {
                    write: true,
                    ..Default::default()
                }
            )
            .err(),
            Some(EISDIR)
        );
        assert!(matches!(
            s.open("/home/Documents", OpenOpts::default()),
            Ok(Opened::Dir)
        ));
    }

    #[test]
    fn traversal_and_odd_paths_are_rejected() {
        let t = Tmp::new("trav");
        let s = Sandbox::new(t.0.join("app")).unwrap();
        fs::write(t.0.join("app/secret"), b"s").unwrap();
        fs::write(t.0.join("outside"), b"o").unwrap();
        for p in [
            "/home/Documents/../secret",
            "/home/Documents/../../outside",
            "/home/../outside",
            "/home/Documents/./a",
            "/home/Documents//a",
            "/home/Documents/a\\b",
            "/home/Documents/.wineglass-x",
            "/home/Documents/.WINEGLASS-x",
            "/home/Documents/sub/../../Library/a",
        ] {
            let e = s.open(p, rw()).err();
            assert!(matches!(e, Some(EACCES) | Some(ENOENT)), "{p}: {e:?}");
            assert!(s.stat(p).is_err(), "{p}");
            assert!(s.mkdir(p).is_err(), "{p}");
            assert!(s.unlink(p).is_err(), "{p}");
        }
        assert_eq!(s.open("/home/secret", rw()).err(), Some(ENOENT));
        assert_eq!(s.open("/homex/Documents/a", rw()).err(), Some(ENOENT));
        assert_eq!(s.open("/etc/passwd", rw()).err(), Some(ENOENT));
        assert_eq!(s.open("/home/Documents/a\0b", rw()).err(), Some(EINVAL));
        let long = format!("/home/Documents/{}", "x".repeat(256));
        assert_eq!(s.open(&long, rw()).err(), Some(ENAMETOOLONG));
        assert!(!t.0.join("app/Documents/a").exists());
        assert_eq!(fs::read(t.0.join("outside")).unwrap(), b"o");
    }

    #[test]
    fn symlinks_are_never_followed() {
        let t = Tmp::new("sym");
        let s = Sandbox::new(t.0.join("app")).unwrap();
        let out = t.0.join("outdir");
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("target"), b"secret").unwrap();
        let docs = t.0.join("app/Documents");
        symlink(&out, docs.join("dirlink")).unwrap();
        symlink(out.join("target"), docs.join("filelink")).unwrap();
        symlink(t.0.join("nonexistent"), docs.join("dangling")).unwrap();
        // Directory symlink as an ancestor.
        assert_eq!(
            s.open(
                "/home/Documents/dirlink/target",
                OpenOpts {
                    read: true,
                    ..Default::default()
                }
            )
            .err(),
            Some(ELOOP)
        );
        assert_eq!(
            s.open("/home/Documents/dirlink/new", rw()).err(),
            Some(ELOOP)
        );
        assert_eq!(s.mkdir("/home/Documents/dirlink/m"), Err(ELOOP));
        assert!(s.readdir("/home/Documents/dirlink").is_err());
        // File symlink / dangling symlink as the final component, create too.
        for p in [
            "/home/Documents/filelink",
            "/home/Documents/dangling",
            "/home/Documents/dirlink",
        ] {
            assert!(
                s.open(
                    p,
                    OpenOpts {
                        read: true,
                        ..Default::default()
                    }
                )
                .is_err(),
                "{p}"
            );
            assert!(s.open(p, rw()).is_err(), "{p}");
            assert!(s.stat(p).is_err(), "{p}");
            assert!(s.truncate(p, 0).is_err(), "{p}");
            assert!(s.rename(p, "/home/tmp/x").is_err(), "{p}");
            assert!(s.rename("/home/Documents/nothing", p).is_err());
        }
        assert!(!out.join("new").exists());
        assert!(!t.0.join("nonexistent").exists());
        assert_eq!(fs::read(out.join("target")).unwrap(), b"secret");
        // Links are invisible in listings.
        assert!(s.readdir("/home/Documents").unwrap().is_empty());
        // Symlinked top-level directory is refused at construction and use.
        fs::remove_dir_all(t.0.join("app/tmp")).unwrap();
        symlink(&out, t.0.join("app/tmp")).unwrap();
        assert!(Sandbox::new(t.0.join("app")).is_err());
        assert_eq!(
            s.open(
                "/home/tmp/target",
                OpenOpts {
                    read: true,
                    ..Default::default()
                }
            )
            .err(),
            Some(ELOOP)
        );
        // Unlinking a planted link removes only the link.
        s.unlink("/home/Documents/filelink").unwrap();
        assert!(out.join("target").exists());
    }

    #[test]
    fn hardlink_special_files_are_refused() {
        let t = Tmp::new("fifo");
        let s = Sandbox::new(t.0.join("app")).unwrap();
        let p = std::ffi::CString::new(t.0.join("app/Documents/fifo").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(p.as_ptr(), 0o600) }, 0);
        assert_eq!(
            s.open(
                "/home/Documents/fifo",
                OpenOpts {
                    read: true,
                    ..Default::default()
                }
            )
            .err(),
            Some(EACCES)
        );
        assert!(s.readdir("/home/Documents").unwrap().is_empty());
    }
}
