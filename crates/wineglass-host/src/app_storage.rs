//! Bounded storage for the approved per-app virtual home directories.
use std::{io, path::Path};

/// Full POSIX-style per-app file sandbox (Documents/Library/tmp).
#[cfg(unix)]
pub mod sandbox;

const MAX_BYTES: usize = 64 * 1024 * 1024;
const ROOTS: [(&str, &[&str]); 3] = [
    ("/home/Documents", &["Documents"]),
    ("/home/Library/Preferences", &["Library", "Preferences"]),
    (
        "/home/Library/Application Support",
        &["Library", "Application Support"],
    ),
];

/// Routes these virtual directories through the protected storage path even
/// when the request's filename fails validation. Never fall back on failure.
pub fn is_scoped_path(path: &str) -> bool {
    ROOTS.into_iter().any(|(prefix, _)| {
        path.strip_prefix(prefix)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
    })
}

fn parse(path: &str) -> io::Result<(&'static [&'static str], &str)> {
    let (dirs, leaf) = ROOTS
        .into_iter()
        .find_map(|(prefix, dirs)| {
            path.strip_prefix(prefix)?
                .strip_prefix('/')
                .map(|leaf| (dirs, leaf))
        })
        .ok_or(io::ErrorKind::InvalidInput)?;
    let reserved_prefix = leaf
        .get(..11)
        .is_some_and(|p| p.eq_ignore_ascii_case(".wineglass-"));
    let stem = leaf
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_uppercase();
    let reserved_device = matches!(
        stem.as_str(),
        "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) || stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    if leaf.is_empty()
        || leaf.len() > 255
        || leaf.ends_with(['.', ' '])
        || reserved_prefix
        || reserved_device
        || leaf
            .chars()
            .any(|c| c.is_control() || "<>:\"/\\|?*".contains(c))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok((dirs, leaf))
}

/// Read opaque bytes only from the caller's current app container. The Windows
/// implementation holds real directory and file handles through validation
/// and I/O; unsupported hosts fail closed rather than use ambient paths.
pub fn read(root: &Path, path: &str) -> io::Result<Vec<u8>> {
    let (dirs, leaf) = parse(path)?;
    #[cfg(windows)]
    {
        windows::read(root, dirs, leaf)
    }
    #[cfg(unix)]
    {
        unix::read(root, dirs, leaf)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (root, dirs, leaf);
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Commit complete bounded bytes in the same approved app directory, or
/// report failure. No truncate/remove-and-retry fallback is permitted.
pub fn atomic_write(root: &Path, path: &str, data: &[u8]) -> io::Result<()> {
    let (dirs, leaf) = parse(path)?;
    if data.len() > MAX_BYTES {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(windows)]
    {
        windows::atomic_write(root, dirs, leaf, data)
    }
    #[cfg(unix)]
    {
        unix::atomic_write(root, dirs, leaf, data)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (root, dirs, leaf);
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Linux/Android: symlinks are refused at every level below the container
/// root, files open with O_NOFOLLOW, and saves are temp + fsync + rename +
/// directory fsync so a kill mid-save leaves the old or the new file.
#[cfg(unix)]
mod unix {
    use super::*;
    use std::{
        fs::{self, File, OpenOptions},
        io::{Read, Write},
        os::unix::fs::OpenOptionsExt,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    fn directory(root: &Path, dirs: &[&str]) -> io::Result<PathBuf> {
        let mut path = root.to_path_buf();
        for d in dirs {
            path.push(d);
            let meta = fs::symlink_metadata(&path)?;
            if !meta.is_dir() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Ok(path)
    }

    pub(super) fn read(root: &Path, dirs: &[&str], leaf: &str) -> io::Result<Vec<u8>> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory(root, dirs)?.join(leaf))?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > MAX_BYTES as u64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(bytes)
    }

    pub(super) fn atomic_write(
        root: &Path,
        dirs: &[&str],
        leaf: &str,
        data: &[u8],
    ) -> io::Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let dir = directory(root, dirs)?;
        let destination = dir.join(leaf);
        // Never replace a symlink or a non-regular destination.
        match fs::symlink_metadata(&destination) {
            Ok(m) if !m.is_file() => return Err(io::ErrorKind::PermissionDenied.into()),
            Ok(_) | Err(_) => {}
        }
        let temp = dir.join(format!(
            ".wineglass-save-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(&temp)?;
            file.write_all(data)?;
            file.sync_all()?;
            fs::rename(&temp, &destination)?;
            if let Ok(d) = File::open(&dir) {
                let _ = d.sync_all();
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{
        ffi::c_void,
        fs::{File, OpenOptions},
        io::{Read, Write},
        os::windows::{
            ffi::OsStrExt,
            fs::OpenOptionsExt,
            io::{AsRawHandle, RawHandle},
        },
        path::{Component, PathBuf, Prefix},
        sync::atomic::{AtomicU64, Ordering},
    };

    const ATTR_DIRECTORY: u32 = 0x10;
    const ATTR_DEVICE: u32 = 0x40;
    const ATTR_REPARSE: u32 = 0x400;
    const SHARE_READ: u32 = 1;
    const SHARE_WRITE: u32 = 2;
    const ACCESS_READ_ATTRIBUTES: u32 = 0x80;
    const ACCESS_DELETE: u32 = 0x1_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FLAG_OPEN_REPARSE: u32 = 0x0020_0000;
    const FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_TYPE_DISK: u32 = 1;
    const FILE_DISPOSITION_INFO: i32 = 4;
    const FILE_RENAME_INFO_EX: i32 = 22;
    const REPLACE_EXISTING: u32 = 1;
    const POSIX_SEMANTICS: u32 = 2;

    #[repr(C)]
    #[derive(Default)]
    struct FileInformation {
        attributes: u32,
        creation: [u32; 2],
        last_access: [u32; 2],
        last_write: [u32; 2],
        volume_serial: u32,
        size_hi: u32,
        size_lo: u32,
        links: u32,
        index_hi: u32,
        index_lo: u32,
    }

    #[repr(C)]
    struct RenameInfo {
        flags: u32,
        root: RawHandle,
        name_len_bytes: u32,
        name: [u16; 1],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileType(file: RawHandle) -> u32;
        fn GetFileInformationByHandle(file: RawHandle, info: *mut FileInformation) -> i32;
        fn SetFileInformationByHandle(
            file: RawHandle,
            class: i32,
            info: *const c_void,
            len: u32,
        ) -> i32;
    }

    fn information(file: &File, directory: bool) -> io::Result<FileInformation> {
        let handle = file.as_raw_handle();
        let mut info = FileInformation::default();
        // Both Win32 calls borrow the live handle and write only the declared struct.
        if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.attributes & (ATTR_REPARSE | ATTR_DEVICE) != 0
            || (info.attributes & ATTR_DIRECTORY != 0) != directory
            || (!directory && info.links != 1)
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(info)
    }

    struct PinnedDirectory {
        path: PathBuf,
        // All ancestors are open without FILE_SHARE_DELETE. Reparse points
        // were opened as links, checked by handle, and rejected, not followed.
        _pins: Vec<File>,
    }

    fn pin(path: &Path) -> io::Result<File> {
        let file = OpenOptions::new()
            .access_mode(ACCESS_READ_ATTRIBUTES)
            .share_mode(SHARE_READ | SHARE_WRITE)
            .custom_flags(FLAG_BACKUP_SEMANTICS | FLAG_OPEN_REPARSE)
            .open(path)?;
        information(&file, true)?;
        Ok(file)
    }

    fn pinned_directory(root: &Path, dirs: &[&str]) -> io::Result<PinnedDirectory> {
        let mut parts = root.components();
        let Some(Component::Prefix(prefix)) = parts.next() else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            || parts.next() != Some(Component::RootDir)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut path = PathBuf::from(prefix.as_os_str());
        path.push("\\");
        let mut pins = vec![pin(&path)?];
        for component in parts {
            let Component::Normal(segment) = component else {
                return Err(io::ErrorKind::InvalidInput.into());
            };
            path.push(segment);
            pins.push(pin(&path)?);
        }
        for d in dirs {
            path.push(d);
            pins.push(pin(&path)?);
        }
        Ok(PinnedDirectory { path, _pins: pins })
    }

    pub(super) fn read(root: &Path, dirs: &[&str], leaf: &str) -> io::Result<Vec<u8>> {
        let directory = pinned_directory(root, dirs)?;
        let file = OpenOptions::new()
            .read(true)
            .share_mode(SHARE_READ)
            .custom_flags(FLAG_OPEN_REPARSE)
            .open(directory.path.join(leaf))?;
        let info = information(&file, false)?;
        let length = (u64::from(info.size_hi) << 32) | u64::from(info.size_lo);
        if length > MAX_BYTES as u64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(bytes)
    }

    struct Staged {
        file: File,
        committed: bool,
    }

    impl Drop for Staged {
        fn drop(&mut self) {
            if !self.committed {
                // Delete only the temporary file this handle owns, never a
                // pathname which could refer to a replacement. No unlink fallback.
                let delete: u8 = 1;
                unsafe {
                    SetFileInformationByHandle(
                        self.file.as_raw_handle(),
                        FILE_DISPOSITION_INFO,
                        (&delete as *const u8).cast(),
                        1,
                    );
                }
            }
        }
    }

    fn stage(directory: &Path) -> io::Result<Staged> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        for _ in 0..16 {
            let name = format!(
                ".wineglass-save-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            );
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .access_mode(GENERIC_WRITE | ACCESS_READ_ATTRIBUTES | ACCESS_DELETE)
                .share_mode(0)
                .custom_flags(FLAG_OPEN_REPARSE)
                .open(directory.join(name))
            {
                Ok(file) => {
                    return Ok(Staged {
                        file,
                        committed: false,
                    })
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }

    fn rename(file: &File, destination: &Path) -> io::Result<()> {
        let name: Vec<u16> = destination.as_os_str().encode_wide().collect();
        let header = std::mem::offset_of!(RenameInfo, name);
        let name_len = name.len() * 2;
        let size = header + name_len + 2;
        // The flexible array follows the initialized C header; this backing
        // vec provides the header's pointer alignment and a trailing zero.
        let mut buffer = vec![0usize; size.div_ceil(std::mem::size_of::<usize>()).max(4)];
        unsafe {
            let data = buffer.as_mut_ptr().cast::<u8>();
            let rename = data.cast::<RenameInfo>();
            std::ptr::addr_of_mut!((*rename).flags).write(REPLACE_EXISTING | POSIX_SEMANTICS);
            std::ptr::addr_of_mut!((*rename).root).write(std::ptr::null_mut());
            std::ptr::addr_of_mut!((*rename).name_len_bytes).write(name_len as u32);
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                data.add(header).cast::<u16>(),
                name.len(),
            );
            if SetFileInformationByHandle(
                file.as_raw_handle(),
                FILE_RENAME_INFO_EX,
                data.cast(),
                size as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    pub(super) fn atomic_write(
        root: &Path,
        dirs: &[&str],
        leaf: &str,
        data: &[u8],
    ) -> io::Result<()> {
        let directory = pinned_directory(root, dirs)?;
        // A reserved, no-share lock serializes cooperating workers without
        // deleting any lock pathname or pre-existing contents.
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .custom_flags(FLAG_OPEN_REPARSE)
            .open(directory.path.join(".wineglass-storage.lock"))?;
        information(&lock, false)?;
        let destination = directory.path.join(leaf);
        let old = match OpenOptions::new()
            .access_mode(ACCESS_READ_ATTRIBUTES)
            .share_mode(SHARE_READ)
            .custom_flags(FLAG_OPEN_REPARSE)
            .open(&destination)
        {
            Ok(file) => {
                information(&file, false)?;
                Some(file)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let mut staged = stage(&directory.path)?;
        information(&staged.file, false)?;
        staged.file.write_all(data)?;
        staged.file.sync_all()?;
        information(&staged.file, false)?;
        rename(&staged.file, &destination)?;
        staged.committed = true;
        drop(old);
        drop(lock);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };
    const DOCUMENT: &str = "/home/Documents/test-save.dat";

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let dir = std::env::temp_dir().join(format!(
                "wineglass-atomic-storage-fixture-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&dir).unwrap();
            fs::create_dir(dir.join("Documents")).unwrap();
            fs::create_dir_all(dir.join("Library").join("Preferences")).unwrap();
            Self(dir)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            assert!(self
                .0
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("wineglass-atomic-storage-fixture-"));
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn app_storage_reopens_and_replaces_exact_opaque_bytes() {
        let f = Fixture::new();
        atomic_write(&f.0, DOCUMENT, b"\xff\0old").unwrap();
        assert_eq!(read(&f.0, DOCUMENT).unwrap(), b"\xff\0old");
        atomic_write(&f.0, DOCUMENT, b"\0\xafnew").unwrap();
        assert_eq!(read(&f.0, DOCUMENT).unwrap(), b"\0\xafnew");
        atomic_write(&f.0, "/home/Library/Preferences/settings", b"\0raw").unwrap();
        assert_eq!(
            read(&f.0, "/home/Library/Preferences/settings").unwrap(),
            b"\0raw"
        );
    }

    #[test]
    fn app_storage_rejects_traversal_archive_device_and_stream_paths() {
        let f = Fixture::new();
        for path in [
            "/app/bundle",
            "/home/Documents/../Library/file",
            "/home/Documents/../file",
            "/home/Documents/file:alt",
            "/home/Documents/CON.txt",
            "/home/Documents/LPT¹",
            "/home/Documents/report.txt. ",
            "/home/Documents/a\\b",
            "/home/Documents/.wineglass-storage.lock",
            "/home/tmp/file",
            "/home/Documents/",
        ] {
            assert_eq!(
                atomic_write(&f.0, path, b"not written").unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{path}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn app_storage_does_not_read_or_replace_a_hardlink() {
        let f = Fixture::new();
        let outside_target = f.0.join("not-a-guest-save");
        fs::write(&outside_target, b"fixture original").unwrap();
        fs::hard_link(&outside_target, f.0.join("Documents/test-save.dat")).unwrap();
        assert!(read(&f.0, DOCUMENT).is_err());
        assert!(atomic_write(&f.0, DOCUMENT, b"replacement").is_err());
        assert_eq!(fs::read(outside_target).unwrap(), b"fixture original");
        assert_eq!(
            fs::read(f.0.join("Documents/test-save.dat")).unwrap(),
            b"fixture original"
        );
    }

    #[cfg(windows)]
    #[test]
    fn app_storage_conflicting_writers_never_publish_a_partial_file() {
        let f = Fixture::new();
        atomic_write(&f.0, DOCUMENT, b"first").unwrap();
        let payloads = [vec![0xb1; 8193], vec![0x4a; 10007]];
        let outcomes = std::thread::scope(|s| {
            let a = s.spawn(|| atomic_write(&f.0, DOCUMENT, &payloads[0]));
            let b = s.spawn(|| atomic_write(&f.0, DOCUMENT, &payloads[1]));
            [a.join().unwrap(), b.join().unwrap()]
        });
        let saved = read(&f.0, DOCUMENT).unwrap();
        assert!(outcomes.iter().any(|r| r.is_ok()), "{outcomes:?}");
        assert!(outcomes
            .iter()
            .zip(payloads)
            .any(|(r, p)| r.is_ok() && saved == p));
    }

    #[cfg(windows)]
    #[test]
    fn app_storage_leaves_old_bytes_when_destination_cannot_be_pinned() {
        use std::os::windows::fs::OpenOptionsExt;
        let f = Fixture::new();
        atomic_write(&f.0, DOCUMENT, b"previous").unwrap();
        let file = fs::OpenOptions::new()
            .write(true)
            .share_mode(0)
            .open(f.0.join("Documents/test-save.dat"))
            .unwrap();
        assert!(atomic_write(&f.0, DOCUMENT, b"replacement").is_err());
        drop(file);
        assert_eq!(read(&f.0, DOCUMENT).unwrap(), b"previous");
    }

    #[cfg(windows)]
    fn junction_fixture(link: &Path, target: &Path) -> io::Result<()> {
        use std::{
            ffi::c_void,
            os::windows::{
                fs::OpenOptionsExt,
                io::{AsRawHandle, RawHandle},
            },
            ptr,
        };

        #[link(name = "kernel32")]
        extern "system" {
            fn DeviceIoControl(
                file: RawHandle,
                control: u32,
                input: *const c_void,
                input_len: u32,
                output: *mut c_void,
                output_len: u32,
                written: *mut u32,
                overlapped: *mut c_void,
            ) -> i32;
        }

        // Test a real directory reparse point even on a workstation without
        // SeCreateSymbolicLinkPrivilege. Both paths are inside a new fixture.
        let target = target.canonicalize()?;
        let native = target.to_str().ok_or(io::ErrorKind::InvalidInput)?;
        let visible = native.strip_prefix(r"\\?\").unwrap_or(native);
        let print_name: Vec<u16> = visible.encode_utf16().collect();
        let substitute: Vec<u16> = format!(r"\??\{visible}").encode_utf16().collect();
        let substitute_size = (substitute.len() * 2) as u16;
        let print_size = (print_name.len() * 2) as u16;
        let mut input = Vec::new();
        input.extend(0xA000_0003u32.to_le_bytes()); // IO_REPARSE_TAG_MOUNT_POINT
        input.extend((8 + substitute_size + 2 + print_size + 2).to_le_bytes());
        input.extend(0u16.to_le_bytes()); // reserved
        input.extend(0u16.to_le_bytes()); // substitute offset from PathBuffer
        input.extend(substitute_size.to_le_bytes());
        input.extend((substitute_size + 2).to_le_bytes());
        input.extend(print_size.to_le_bytes());
        for unit in substitute
            .into_iter()
            .chain([0])
            .chain(print_name)
            .chain([0])
        {
            input.extend(unit.to_le_bytes());
        }
        fs::create_dir(link)?;
        let file = fs::OpenOptions::new()
            .write(true)
            .share_mode(0)
            .custom_flags(0x0200_0000 | 0x0020_0000)
            .open(link)?;
        let mut returned = 0;
        if unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                0x0009_00A4,
                input.as_ptr().cast(),
                input.len() as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn app_storage_rejects_file_symlinks() {
        use std::os::windows::fs::symlink_file;
        let f = Fixture::new();
        let outside = f.0.join("not-a-guest-save-directory");
        fs::create_dir(&outside).unwrap();
        let target = outside.join("test-save.dat");
        fs::write(&target, b"unaltered").unwrap();
        let file_link = f.0.join("Documents/test-save.dat");
        match symlink_file(&target, &file_link) {
            Ok(()) => {
                assert!(read(&f.0, DOCUMENT).is_err());
                assert!(atomic_write(&f.0, DOCUMENT, b"replacement").is_err());
                assert_eq!(fs::read(&target).unwrap(), b"unaltered");
                fs::remove_file(file_link).unwrap();
            }
            Err(e) if e.raw_os_error() == Some(1314) => {
                eprintln!("Windows file-symlink fixture lacks permission; directory junction is tested separately");
            }
            Err(e) => panic!("could not create fixture symlink: {e}"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn app_storage_rejects_directory_junctions() {
        // Use a fresh fixture: a rejected file write can leave the reserved
        // storage lock in its Documents folder, so it cannot be reused here.
        let f = Fixture::new();
        let outside = f.0.join("not-a-guest-save-directory");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("test-save.dat"), b"unaltered").unwrap();
        fs::remove_dir(f.0.join("Documents")).unwrap();
        junction_fixture(&f.0.join("Documents"), &outside).unwrap();
        assert_eq!(
            fs::read(f.0.join("Documents/test-save.dat")).unwrap(),
            b"unaltered"
        );
        assert!(read(&f.0, DOCUMENT).is_err());
        assert!(atomic_write(&f.0, DOCUMENT, b"replacement").is_err());
        assert_eq!(
            fs::read(outside.join("test-save.dat")).unwrap(),
            b"unaltered"
        );
        fs::remove_dir(f.0.join("Documents")).unwrap();
    }
}
