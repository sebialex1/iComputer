# entropy_stubs (#2)

## Scope
Audit host-backed entropy for the guest: /dev/urandom|random|srandom virtual fds, getentropy, arc4random*, SecRandomCopyBytes, CCRandomGenerateBytes.

## Already present (4f7d50f)
open (O_RDONLY, O_CLOEXEC/O_NONBLOCK ok, write/create -> EACCES, bad flags EINVAL), read (never EOF, capped 4096 short reads), pread/lseek -> ESPIPE, fstat (S_IFCHR), close, getentropy (<=256 else EIO), arc4random/_buf/_uniform (unbiased), SecRandom/CCRandom.

## Gaps found and fixed (crates/wineglass-frameworks/src/posix_bundle_io.rs)
- stat/lstat(/dev/urandom...) returned ENOENT via stdio_extra; now S_IFCHR 0666 (also stat$INODE64, stat64). Other paths fall through to prior handler.
- fstat mode 0444 -> 0666 (what OpenSSL 1.x / libc expect of urandom).
- fcntl F_GETFD/F_SETFD/F_GETFL/F_SETFL on virtual fds now track FD_CLOEXEC and O_NONBLOCK (Entry gained cloexec/nonblock); others fall through.
- poll on virtual-only pollfd sets: always ready (POLLIN/POLLOUT echoed); mixed sets fall through to the socket poll.
- arc4random_stir / arc4random_addrandom: no-op success.
- New test entropy_fd_ops_stat_fcntl_poll_cloexec.

## Commands / test output
/tmp/wg-build.sh test -p wineglass-frameworks --offline --locked posix_bundle_io
Result: NOT RUN TO COMPLETION. First attempt failed in wineglass-host (sandbox.rs `Kind: Ord`, another agent's in-progress file); retry failed in wineglass-runtime (pthreads.rs missing cond_deadline/extra_call/dispatch_job_done, E0583 missing module) - other agents' work. My change is uncompiled/untested.

## Measured evidence
None (no compile yet; no device test).

## Blockers
Shared tree not compiling due to other agents' edits.

## Requested integration
Register order: install() calls install_entropy_fd_ops after prior stat/fcntl/poll handlers exist; orchestrator should confirm guest_tcp's poll/fcntl are registered before posix_bundle_io::install, otherwise the fallback is None (poll->EINVAL, fcntl->EBADF for non-virtual fds).
Not done: getrandom (Linux-only, not a Darwin symbol), dup/ioctl on virtual fds.

## Exact next step
When tree builds: /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked posix_bundle_io; fix any compile errors in the new install_entropy_fd_ops block and test.
