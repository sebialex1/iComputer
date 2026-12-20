# lifecycle_surface (#12)

## Scope
Audit of surface/texture lifetime across home/resume in renderer.rs and platform.rs.

## Findings and fixes
1. BUG: `Gpu::paint` uploaded egui texture deltas only after acquiring a frame. If acquire failed (Lost/Outdated/Timeout) or there was no surface, the one-time font atlas/icon upload was dropped, leaving blank UI forever. Fixed: uploads and frees happen first, always.
2. Device lost: added device-lost callback + `is_lost()`; host rebuilds Gpu (and ends a running guest, since the guest shell cannot re-upload textures). OutOfMemory on acquire also flags rebuild.
3. Default wgpu uncaptured-error handler panics (aborts app); replaced with a logging handler.
4. Rebuild fallback (attach failed) with a guest running now leaves the guest instead of drawing with missing textures.
5. LowMemory event handled, and Pause: `device.poll(Poll)` via `Gpu::trim()`. No larger cache to drop was found; no claim of measured savings.
6. Backgrounded loop polled every 16 ms (and guest forced dirty); now 250 ms when no surface (`idle_timeout`).
7. Resize/rotation: already clamped and live-size checked in `frame`; refactored to shared `clamp_extent`.

## Files changed
crates/wineglass-android/src/renderer.rs, platform.rs

## Tests added (desktop-testable, pure logic)
renderer::tests (acquire-error policy, extent clamp), platform::lifecycle_tests (idle timeout).

## Commands run / output
`/tmp/wg-build.sh ndk ... check --locked`: failed in dependencies owned by other agents (wineglass-runtime: missing module `dispatch`; earlier wineglass-host `Kind: Ord`), before reaching this crate. So NOT compile-checked yet. Not device-tested; leak stress (repeated home/resume) not measured.

## Blockers
Workspace deps currently broken by in-flight edits of others.

## Requested integration
None.

## Exact next step
Re-run ndk check and `test -p wineglass-android --lib` once deps compile; fix any API mismatch (wgpu 0.20: `set_device_lost_callback`, `on_uncaptured_error`, `Maintain::Poll`); then on a CI APK run 20x home/resume and compare RSS via `adb shell dumpsys meminfo`.
