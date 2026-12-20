# objc_unresolved (#21)

## Scope
Existing behaviour (checked): unresolved function imports are bound to stubs with no handler; cpu.rs `step_instruction`
returns `ExecError::UnknownImport` (abort) on first call. guest.rs only logged the list. `objc_msgSend` (frameworks lib.rs) has no
unknown-selector accounting. Not touched (not owned): runtime cpu.rs, frameworks.

## Files changed
- crates/wineglass-objc/src/missing.rs (new): `MissingApiLog` (dedupe by kind+name; calls, main-thread calls, return_used / return_unknown counts, first call site), `impact()` score = calls + 4*main + 2*ret_used + ret_unknown, `ranked()`, `summary(n)`, `SharedMissingApi`, `SAFE_DEFAULT = 0`.
- crates/wineglass-objc/src/lib.rs: `pub mod missing;`
- crates/wineglass-android/src/guest.rs: after build_plan, every missing function import (non-`$` symbols) gets a registered handler returning 0 and recording into the log (first hit logged once); ranked top-20 summary logged after the guest run. Return-use is unknowable in the interpreter, so imports count as `ret_unknown`.

## Commands / tests
- `/tmp/wg-build.sh test -p wineglass-objc --offline --locked`: 5 passed (3 new).
- Android check: NOT verified. `wineglass-runtime` currently fails to compile from another agent's in-progress change (E0583/E0599, missing `dispatch_job_done`, pthreads.rs). guest.rs change is compile-unchecked; desktop/device untested.

## Blockers
Runtime build broken by another agent; re-run `ndk ... check` once fixed.

## Requested integration
1. frameworks objc_msgSend fallthrough (unknown selector): create a `SharedMissingApi` in FrameworkState and, where no branch handles the message, call
   `missing.with(|l| l.record_selector(cls_name_opt.as_deref(), &sel_name, is_class_recv, a.on_main_thread, a.call_site));` then `return StubOutcome::Return(wineglass_objc::missing::SAFE_DEFAULT)` (nil/NO). Expose it so guest.rs can merge/print one summary.
2. Optional in cpu.rs: replace `None => Err(UnknownImport)` with Return(0) + record, for non-Android hosts (CLI).

## Exact next step
Apply (1), fix runtime build, run android check, then push CI APK and read the "missing API summary" line in logcat.
