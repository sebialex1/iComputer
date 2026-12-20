//! `readlink(2)` for the Darwin guest ABI: what goes in the buffer and which
//! errno a failure carries.
//!
//! The rules come from Darwin's own sources, not from Linux habits:
//!
//! * "`readlink()` places the contents of the symbolic link `path` in the buffer
//!   `buf`, which has size `bufsize`. `readlink` does not append a NUL character
//!   to `buf`", and it "returns the count of characters placed in the buffer".
//! * The lookup is `NOFOLLOW`, and every object that is not a symbolic link is
//!   refused: xnu's `readlinkat_internal` returns `EINVAL` when
//!   `vp->v_type != VLNK`, before any copy happens.
//! * The count is `bufsize - uio_resid`, so the number returned is exactly how
//!   much of the target fitted. A zero-length buffer therefore places nothing and
//!   reports `0`; a short buffer truncates rather than failing, which is what
//!   POSIX allows and what this arithmetic produces.
//! * The other documented failures are `EACCES` (search permission denied on a
//!   path component), `EFAULT` (the buffer is outside the process's address
//!   space), `ENOENT` (no such file), `ENOTDIR` (a path component is not a
//!   directory), and `ELOOP` (too many symbolic links while resolving the path).
//!
//! This module is the decision layer, in the shape the other `os_*` stubs use: the
//! caller resolves the guest path and reports what it found as a [`PathState`],
//! and this decides the result. The `EFAULT` case is the caller's check, because
//! only the stub knows whether the guest pointer range is mapped; the constant is
//! here so the caller reports the same number.

/// `ENOENT` — the named file does not exist.
pub const ENOENT: i32 = 2;
/// `EIO` — an I/O error occurred while reading from the file system.
pub const EIO: i32 = 5;
/// `EACCES` — search permission is denied for a component of the path prefix.
pub const EACCES: i32 = 13;
/// `EFAULT` — the buffer extends outside the process's address space.
pub const EFAULT: i32 = 14;
/// `ENOTDIR` — a component of the path prefix is not a directory.
pub const ENOTDIR: i32 = 20;
/// `EINVAL` — the named file is not a symbolic link.
pub const EINVAL: i32 = 22;
/// `ELOOP` — too many symbolic links were encountered in the path.
pub const ELOOP: i32 = 62;

/// What the caller's path lookup found, following the lookup with `NOFOLLOW`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathState<'a> {
    /// The path does not exist.
    Missing,
    /// A component of the path is not a directory.
    NotADirectory,
    /// Search permission was denied for a component of the path prefix.
    SearchDenied,
    /// Resolving the path hit too many levels of symbolic links.
    TooManyLinks,
    /// The path exists but is not a symbolic link.
    NotASymlink,
    /// The path is a symbolic link with this target, as bytes, without a NUL.
    Symlink(&'a [u8]),
}

/// The result of a `readlink` call, before the bytes are placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Readlink {
    /// Success: place this many leading bytes of the target in the buffer, and
    /// leave the rest of the buffer untouched. `truncated` records whether the
    /// buffer was too small to hold the whole target, which a caller may want to
    /// log; Darwin itself does not report it.
    Copied { bytes: usize, truncated: bool },
    /// Failure with this errno.
    Failed(i32),
}

/// Decide a `readlink(path, buf, bufsize)` call.
pub fn readlink(state: PathState<'_>, bufsize: usize) -> Readlink {
    match state {
        PathState::Missing => Readlink::Failed(ENOENT),
        PathState::NotADirectory => Readlink::Failed(ENOTDIR),
        PathState::SearchDenied => Readlink::Failed(EACCES),
        PathState::TooManyLinks => Readlink::Failed(ELOOP),
        PathState::NotASymlink => Readlink::Failed(EINVAL),
        PathState::Symlink(target) => {
            let bytes = target.len().min(bufsize);
            Readlink::Copied {
                bytes,
                truncated: target.len() > bufsize,
            }
        }
    }
}

/// Decide a `readlink` call and place the bytes, which is the guest-visible
/// effect: the target's leading `bytes` bytes in `buf`, nothing else written, and
/// no NUL appended. Returns the count Darwin would return, or the errno as `Err`.
pub fn fill_into(state: PathState<'_>, buf: &mut [u8]) -> Result<usize, i32> {
    match readlink(state, buf.len()) {
        Readlink::Failed(errno) => Err(errno),
        Readlink::Copied { bytes, .. } => {
            let PathState::Symlink(target) = state else {
                // `readlink` only reports bytes for a symlink.
                return Err(EINVAL);
            };
            buf[..bytes].copy_from_slice(&target[..bytes]);
            Ok(bytes)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_path_is_enoent() {
        assert_eq!(readlink(PathState::Missing, 64), Readlink::Failed(ENOENT));
        let mut buf = [0xaau8; 8];
        assert_eq!(fill_into(PathState::Missing, &mut buf), Err(ENOENT));
        // A failure writes nothing.
        assert_eq!(buf, [0xaau8; 8]);
    }

    #[test]
    fn a_path_that_is_not_a_symlink_is_einval() {
        // This is the documented failure: "The named file is not a symbolic link."
        assert_eq!(
            readlink(PathState::NotASymlink, 64),
            Readlink::Failed(EINVAL)
        );
        let mut buf = [0u8; 4];
        assert_eq!(fill_into(PathState::NotASymlink, &mut buf), Err(EINVAL));
        assert_eq!(buf, [0u8; 4]);
    }

    #[test]
    fn the_other_path_failures_carry_their_own_errno() {
        assert_eq!(
            readlink(PathState::SearchDenied, 8),
            Readlink::Failed(EACCES)
        );
        assert_eq!(
            readlink(PathState::NotADirectory, 8),
            Readlink::Failed(ENOTDIR)
        );
        assert_eq!(
            readlink(PathState::TooManyLinks, 8),
            Readlink::Failed(ELOOP)
        );
    }

    #[test]
    fn a_target_that_fits_is_copied_whole_with_no_nul() {
        let target = b"/usr/lib/libSystem.B.dylib";
        let mut buf = [0x5au8; 32];
        let n = fill_into(PathState::Symlink(target), &mut buf).expect("readlink");
        assert_eq!(n, target.len());
        assert_eq!(&buf[..n], target);
        // No NUL appended: the byte after the target is the one that was there.
        assert_eq!(buf[n], 0x5a);
        assert!(!matches!(
            readlink(PathState::Symlink(target), 32),
            Readlink::Copied {
                truncated: true,
                ..
            }
        ));
    }

    #[test]
    fn a_short_buffer_truncates_instead_of_failing() {
        let target = b"/private/var/containers/Bundle/Application";
        let mut buf = [0u8; 8];
        let n = fill_into(PathState::Symlink(target), &mut buf).expect("readlink");
        assert_eq!(n, 8);
        assert_eq!(&buf[..], &target[..8]);
        assert_eq!(
            readlink(PathState::Symlink(target), 8),
            Readlink::Copied {
                bytes: 8,
                truncated: true
            }
        );
    }

    #[test]
    fn a_zero_length_buffer_places_nothing_and_reports_zero() {
        // xnu computes the count as bufsize - uio_resid, so an empty buffer means
        // zero bytes moved and a successful return of 0.
        let target = b"/tmp";
        let mut buf: [u8; 0] = [];
        assert_eq!(fill_into(PathState::Symlink(target), &mut buf), Ok(0));
        assert_eq!(
            readlink(PathState::Symlink(target), 0),
            Readlink::Copied {
                bytes: 0,
                truncated: true
            }
        );
    }

    #[test]
    fn an_exactly_sized_buffer_is_not_truncated() {
        let target = b"/tmp/x";
        assert_eq!(
            readlink(PathState::Symlink(target), target.len()),
            Readlink::Copied {
                bytes: target.len(),
                truncated: false
            }
        );
    }
}
