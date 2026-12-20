# dispatch_pthread_sysctl (#26)

## Scope
GCD dispatch, pthread semantics, sysctl/sysconf, condvar wake/timedwait audit. Desktop-tested / compile-checked only; nothing measured on device.

## Audit findings (pre-existing code)
- pthread_cond_wait/signal/broadcast, mutex kinds (normal/errorcheck/recursive), TLS keys + destructors, join/detach: logic reviewed, no wake bug found. Signal before wait is correctly lost; signalled waiter moves to the mutex queue if the mutex is held; unlock hands off FIFO.
- Missing entirely (guest would hit "unimplemented"/unresolved import): pthread_cond_timedwait(_relative_np) (this is what Rust std Condvar::wait_timeout uses, so the HTTP worker pool timeouts would have failed), pthread_once, rwlocks, pthread_main_np/getname_np, os_unfair_lock, all of libdispatch except dispatch_time/dispatch_once_f, sysctl/sysctlbyname/sysconf/getpagesize.
- pthread_cond_init rejected any non-NULL condattr with ENOTSUP; now accepted (attrs ignored).
- Static mutex initialisers for errorcheck/recursive (sig 0x32AAABA1/2) were rejected; now bound with the right kind.
- `Threads::resume(MAIN, None)` used to clear a pending main status; now keeps it (needed so ETIMEDOUT survives a wait for the mutex).

## Files changed
- crates/wineglass-runtime/src/cpu/pthreads.rs: Wait variants (timed Condition, DispatchSemaphore/Group/Sync, RwLock), Worker.job, timedwait arm, static mutex sigs, job-completion hooks in finish/abandon.
- crates/wineglass-runtime/src/cpu/pthreads/sync_extra.rs (new): timeouts, rwlock, pthread_once, os_unfair_lock, getname_np, main_np, tests.
- crates/wineglass-runtime/src/cpu/pthreads/dispatch.rs (new): libdispatch.
- crates/wineglass-runtime/src/cpu/pthreads/sleep.rs: deadlines of timed waits/dispatch timers feed the sleeper service (3 small edits; file had no other owner).
- crates/wineglass-runtime/src/stubs/procinfo.rs: registers the scheduler ops, condattr/mutexattr_gettype/sched_yield stubs.
- crates/wineglass-runtime/src/stubs/procinfo/sysinfo.rs (new): sysctl, sysctlbyname, sysconf, getpagesize.

## Behaviour
- Dispatch: each job runs on a detached guest worker. Serial queues FIFO one at a time; concurrent queues parallel; barriers exclusive; blocks are copied (stack blocks outlive caller). dispatch_after/timers, groups (enter/leave/wait/notify/async), semaphores with timeouts (return 49 on timeout), apply, sync (inline tail-call when queue idle, else caller parks), once.
- sysctl: iPhone14,5 / D17AP, 6 cpus, 4 GiB, 16 KiB pages, Darwin 22.1.0, osversion 20B82, kern.boottime from host uptime, hw.optional.* = 1. Numeric MIBs for common kern/hw/vm ids. Unknown name ENOENT, writes EPERM, short buffer ENOMEM with size written back, null oldp reports size. hw.cpufrequency absent as on iOS.

## Limitations
- Main queue is a serial queue run on a worker, not the guest main thread (pthread_main_np is 0 inside it). True main-thread draining needs runloop integration in cpu.rs/frameworks.
- Handles are never freed (dispatch_release no-op): 16 MiB cap of 64-byte slots (~260k objects).
- dispatch_once in-progress state not modelled (cooperative; second caller sees done early). pthread_once likewise.
- No dispatch sources, no queue-specific data, no QoS.
- Recursive os_unfair_lock_lock is an error (Darwin aborts).

## Commands run
- /tmp/wg-build.sh check -p wineglass-runtime --offline --locked: clean
- /tmp/wg-build.sh test -p wineglass-runtime --offline --locked --lib -- sysinfo sync_extra pthreads

## Test output
`test result: ok. 32 passed; 0 failed` (11 new sync_extra tests + 3 sysinfo tests + existing pthread tests).
Full runtime lib: 345 passed, 1 failed: `guest_tcp::readiness::tests::guest_poll_rejects_unmodeled_urgent_events...` (net work in progress by another agent, not touched by me).

## Measured evidence
Desktop unit tests only: timed wait with 8 ms relative timeout returns ETIMEDOUT after >= 8 ms holding the mutex; dispatch_after 12 ms block does not run before deadline; FOREVER never fires. No device measurements.

## Blockers
None.

## Requested integration
1. Data symbol for the main queue: ObjC/Swift code often reads `_dispatch_main_q` directly (dispatch_get_main_queue is a macro). Orchestrator should register `_dispatch_main_q` as a guest data symbol whose address equals the value returned by `dispatch_get_main_queue` (or make that stub return the symbol address) and `_dispatch_queue_attr_concurrent` as a non-null data symbol (any non-zero address works for `dispatch_queue_create`'s attr check).
2. `dispatch_once_f` in wineglass-frameworks/src/lib.rs:3026 is kept as is; if it overrides nothing else, no change needed.

## Exact next step
Push CI APK, run the guest HTTP worker pool on device and watch `[wineglass:threadop]` log for pthread_cond_timedwait statuses; then add runloop-driven main-queue draining.
