# guest_tls_audit (#4)

## Scope
Audit of the guest libcurl 7.48 + OpenSSL path after URL parse, over stubs guest_tcp*.rs, guest_addrinfo.rs, net_extra.rs.

## Findings (per libc import)
OK (read in code): socket (AF_INET/6, SOCK_STREAM only), connect (nonblocking only, EINPROGRESS), send/recv (+$NOCANCEL, flags 0/MSG_DONTWAIT, nonblock only), fcntl F_GETFD/SETFD/GETFL/SETFL (arm64 stack varargs), getsockopt SO_ERROR (one-shot)/SO_TYPE/TCP_NODELAY/SO_NOSIGPIPE, getpeername/getsockname, shutdown, select/poll (with GuestWait), getaddrinfo/freeaddrinfo/gai_strerror, inet_pton/ntop, time/gettimeofday/clock_gettime/mach_absolute_time (stubs.rs), arc4random*/getentropy/SecRandomCopyBytes (posix_bundle_io.rs), getenv.
Wrong/missing:
1. setsockopt returned ENOPROTOOPT for SO_KEEPALIVE, SO_REUSEADDR, SO_SNDBUF, SO_RCVBUF, TCP_KEEPALIVE/KEEPINTVL/KEEPCNT (curl issues these best-effort). FIXED (accepted, validated, ignored).
2. issetugid not registered; OpenSSL calls it before getenv(OPENSSL_CONF) -> "unknown import" abort. FIXED in net_extra (returns 0).
3. sigprocmask/pthread_sigmask not registered (curl alarm/sigsetjmp resolver path). FIXED (0, empty old set).
4. getenv (stubs.rs, not owned) always NULL: OPENSSL_CONF/SSL_CERT_FILE unset. Acceptable (no config loaded); curl needs CURLOPT_CAINFO or compiled default.
5. stat/lstat (stdio_extra.rs, not owned) always ENOENT: CAfile/CApath checks fail; OpenSSL hash-dir CApath lookups simply miss (fine), but a stat of the bundle fails. Shim written (below).
6. Not registered anywhere, not verifiable without the guest import list: nanosleep, mktime, timegm, localtime_r, strftime (curl date parsing uses its own parser; cookies/Date via curl_getdate -> gmtime_r exists), uname, sysctl, getservbyname, pthread_once, setlocale, opendir/readdir. Unknown imports fail loudly at call time, so they surface from a real run; add on evidence.
7. Blocking sockets: connect/send/recv return ENOTSUP; curl sets O_NONBLOCK first so OK, but OpenSSL BIO on a blocking fd would fail. Not changed.
8. sendto/recvfrom/ioctl(FIONBIO) fail (net_extra); curl 7.48 uses fcntl on Darwin, OK.

## CA store feasibility
Feasible, via a virtual file. webpki-roots (in Cargo.lock) is NOT usable: it only has subject/SPKI, not full X.509 DER, which OpenSSL needs. Feed PEMs instead: on Android concatenate /system/etc/security/cacerts/* (PEM + text dump; pem_blocks strips text), or embed a Mozilla cacert.pem at build time (include_bytes, ~200 KB). Implemented in guest_tcp_ca_bundle.rs: pem_blocks, build_bundle (dedupe), set_bundle/bundle (host sets once), install_stat shim (0444 regular file, size). Virtual paths: /etc/ssl/cert.pem and /etc/ssl/certs/ca-certificates.crt. Serving the bytes needs open/fopen/read hooks in posix_bundle_io.rs / streams.rs (not mine).

## Files changed
- crates/wineglass-runtime/src/stubs/guest_tcp.rs (setsockopt tuning options + test)
- crates/wineglass-runtime/src/stubs/net_extra.rs (issetugid, sigprocmask, pthread_sigmask + test; `pub mod ca_bundle` via #[path])
- crates/wineglass-runtime/src/stubs/guest_tcp_ca_bundle.rs (new, 2 tests)

## Commands / test output
`/tmp/wg-build.sh test -p wineglass-runtime --offline --locked --lib -- net_extra guest_tcp ca_bundle` and `check -p wineglass-runtime`: NOT run to completion. Build fails in other agents' in-flight files only: `cpu/pthreads.rs:4 mod dispatch;` file not found (dispatch_extra_call, dispatch_job_done missing); earlier wineglass-host app_storage/sandbox.rs `Kind: Ord`. No errors from my files were reported, but they are unverified: untested, not compiled-clean.

## Measured evidence
None (no device test; code reading only).

## Blockers
Runtime crate does not compile due to the pthreads dispatch module (owner of cpu/pthreads). Re-run the test command above once fixed.

## Requested integration
1. After `stdio_extra::install(self)` in stubs.rs install_builtins: `net_extra::ca_bundle::install_stat(self);` (must come after stdio_extra, which registers stat).
2. In posix_bundle_io.rs open/fopen/read paths: if `net_extra::ca_bundle::is_ca_bundle_path(path)` and `bundle()` is Some, serve its bytes as a read-only file. (net_extra may need `pub(crate) mod` visibility.)
3. Host at launch: `ca_bundle::set_bundle(ca_bundle::build_bundle(pem_texts))` from /system/etc/security/cacerts/* (Android) or embedded cacert.pem.
4. Guest app must use that path as CURLOPT_CAINFO; otherwise curl's compiled-in default decides.

## Exact next step
Fix/land the pthreads dispatch module, run the test command, then apply integration 1-3.
