# posix_fileio (#25)

## Scope
Writable POSIX file IO for the guest, confined to a per-app sandbox, plus /dev/null and /dev/zero. Previously `open` served only app-bundle files (read-only).

## Files changed
- NEW crates/wineglass-host/src/app_storage/sandbox.rs (unix only): path resolution, traversal and symlink refusal, open/stat/mkdir/rmdir/unlink/rename/truncate/readdir, Darwin errno mapping, 256 MiB per-file cap.
- crates/wineglass-host/src/app_storage.rs: `#[cfg(unix)] pub mod sandbox;` (one line).
- NEW crates/wineglass-frameworks/src/posix_sandbox_io.rs: guest ABI handlers (own fd range 0x4000_0100..+256, DIR* handles 0x4000_2000..+64). Mounted as a child of posix_bundle_io via `#[path]` plus `install_sandbox()` (small addition after the imports in posix_bundle_io.rs; the entropy section is untouched).
- bundle_file_manager.rs: not changed (no need).

## Design
- Virtual paths: /home/{Documents,Library,tmp}/... under AppContainer.root. /home lists the three. Anything else under /home is ENOENT.
- Rejected: `.`, `..`, empty components (`//`), backslash, NUL, components over 255 bytes, `.wineglass-*` reserved names.
- Every ancestor is checked with symlink_metadata. A symlink anywhere on the path gives ELOOP. The last component is opened with O_NOFOLLOW, and only regular files and directories are ever opened (FIFOs are refused). Symlinks are hidden from readdir. unlink of a planted link removes only the link.
- Syscalls: open/open$NOCANCEL/creat (O_RDONLY/WRONLY/RDWR, CREAT, EXCL, TRUNC, APPEND, DIRECTORY, NONBLOCK, CLOEXEC; unknown flags give EINVAL), close, read/write/pread/pwrite (+$NOCANCEL), lseek, fstat/stat/lstat (+$INODE64, 64) with the Darwin 144-byte layout, access, mkdir, rmdir, unlink, rename (one side outside /home gives EXDEV), truncate/ftruncate, fsync/fdatasync, fcntl (GETFD/SETFD/GETFL/SETFL/FULLFSYNC/NOCACHE/GETPATH), flock/fchmod/fchown (no-ops), opendir/readdir/readdir_r/rewinddir/closedir (Darwin dirent, includes . and ..).
- Layering: each handler serves only its own fd range or path namespace and otherwise calls the previous handler, so bundle files, entropy devices and sockets still work.
- /dev/null and /dev/zero: S_IFCHR stat, reads/writes/lseek behave correctly, and zero reads are capped at 1 MiB per call. Other /dev nodes are not served.

## Commands run
- /tmp/wg-build.sh test -p wineglass-host --offline --locked sandbox
- /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked posix
- (crates/wineglass-android) /tmp/wg-build.sh ndk -t arm64-v8a -P 26 check --locked

## Test output
- host sandbox: `test result: ok. 5 passed`
- frameworks posix*: `test result: ok. 18 passed; 0 failed` (9 new sandbox_io tests plus the existing bundle/entropy tests)
- Android arm64 check: `Finished dev profile` (only dead-code warnings until integrated)
- The escape tests cover `..`, `//`, `/home/../outside`, a dir symlink, a file symlink, a dangling link, a symlinked top-level dir, and a FIFO. They run through open/stat/unlink/truncate/mkdir/rename/opendir, and the outside file is checked to be unchanged afterwards.

## Measured evidence
Desktop unit tests only. Compile-checked for Android, not run on the device.

## Blockers / limitations
- Windows: the sandbox is `cfg(unix)`, so the Windows host does not get it (nsdata_storage still has its Windows path).
- The check-then-open window is not closed against a concurrent host-side attacker. The guest has no symlink primitive, so this only matters if something outside the guest plants links. A full fix needs openat2/RESOLVE_BENEATH via libc.
- Not implemented: dup/dup2, symlink/link/readlink, chmod/utimes, fdopendir/getdirentries, mmap of sandbox fds, per-app total quota (only the per-file 256 MiB cap).
- Existing test `entropy_srandom_pread_egd_and_other_devices` expects /dev/null and /dev/zero to be ENOENT. That is still true for posix_bundle_io::install alone, but it will not hold once the sandbox is installed on top.

## Requested integration
In crates/wineglass-frameworks/src/lib.rs after `registry.register("close$NOCANCEL", close);` add:
```rust
#[cfg(unix)]
posix_bundle_io::install_sandbox(registry, state.clone());
```
Nothing else is needed.

## Exact next step
Apply the snippet, push a CI APK, and on the device check that a guest app can create, write, and read back a file in Documents. Then decide whether to add the openat2 hardening.
