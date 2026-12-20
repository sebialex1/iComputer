# touch_mapping (#15)
## Scope
Surface px -> guest points transform, multi-touch reduction, cancel handling.
## Files changed
- crates/wineglass-android/src/touch.rs: added Rotation, Insets, TouchMapper (with_scale/fit/map), Action, Pointer, GuestEvent, PointerTracker, Gesture::cancel; 5 new tests.
- crates/wineglass-frameworks/src/touch.rs: Cancelled no longer overwrites last location; new test.
## Findings
No px->point transform existed in either file (only slop gesture + guest delivery). Added it as pure code; not yet wired into the JNI/input path.
## Commands / results
- `rustc --test touch.rs` standalone (cargo test -p wineglass-android blocked: wineglass-host fails to compile, app_storage/sandbox.rs:371 `Kind: Ord` missing, another agent's file): 9 passed, 0 failed.
- `/tmp/wg-build.sh test -p wineglass-frameworks --offline --locked touch`: ok (4 passed incl. new cancel test).
Desktop-tested only; nothing measured on device.
## Blockers
wineglass-host build error above (not my file).
## Requested integration
Android input code should build a TouchMapper from the display_profile scale, window insets (cutout) and rotation, feed MotionEvents through PointerTracker (JNI must pass action, acting pointer id, all pointers), and send GuestEvent to prepare_touch (Began/Moved/Ended/Cancelled). Rotate mapper on surface change; call Gesture::cancel on ACTION_CANCEL.
## Next step
Wire into the android input handler; verify on device with CI APK.
