# gestures (#16)

## Scope
Which gestures need host work beyond raw multi-touch. Swipe/pinch/long-press are UIKit recognizers in the guest; host must deliver faithful per-finger touches. No recognizers synthesised.

## Findings (from code reading; not measured on device)
1. platform.rs `read_input` takes only `motion.pointer_index()` pointer. For Move that is index 0, so secondary-finger moves are dropped; PointerDown of a 2nd finger is fed as a second Down of the single-gesture state (corrupts it). Two-finger touches are NOT delivered today.
2. Guest bridge is single-pointer: frameworks `touch.rs` (`GuestTouch` has no finger id; "one slot for the single-pointer bridge"), `SurfacePointer` has no id, guest.rs coalesces Move runs. Pinch/rotation therefore cannot work until frameworks/graphics gain multi-touch. Owners other than me.
3. Timing: guest timestamps use host receive time (`received_at`/Instant::now), not Android MotionEvent event_time; long-press (UIKit minimumPressDuration) and swipe velocity are derived from them, so batching jitter shows up. Use event time.
4. Back-gesture edge swipes are stolen by the system; needs exclusion rects (Java `View.setSystemGestureExclusionRects`, API 29+; max 200dp/edge).

## Files changed
- crates/wineglass-android/src/gestures.rs (new): `Tracker` (per-finger id/phase/event time, multi-pointer Move, Cancel for all), `edge_exclusions`, `held_seconds`. Pure std.

## Commands run
`rustc --edition 2021 --test gestures.rs` (standalone; module not registered so cargo not used).

## Test output
running 5 tests ... test result: ok. 5 passed; 0 failed

## Measured evidence
Desktop unit tests only. Nothing compile-checked under NDK or on device.

## Blockers
Multi-touch to guest needs: finger id in SurfacePointer/GuestTouch, multi-touch set in frameworks touch.rs, no Move coalescing across different ids (guest.rs). Not my files.

## Requested integration
- lib.rs: `mod gestures;` (add `#[allow(dead_code)]` until used).
- platform.rs read_input: build `Vec<Finger>` from `motion.pointers()` (pointer.pointer_id()), action_index = motion.pointer_index(), time_ns = motion.event_time() ns; call `Tracker::feed`; route launcher through first finger only, guest through all.
- Java shim (activity): after layout, `view.setSystemGestureExclusionRects(...)` using `edge_exclusions(w,h,density,24,200)`; opt-in for guests (default off for launcher).
- guest.rs: coalesce Move only for same finger id; pass event time as timestamp.

## Exact next step
Orchestrator applies lib.rs/platform.rs patch, then frameworks owner adds finger id + multi-touch set; then device-test a two-finger pinch.
