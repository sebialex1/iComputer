# viewport_display (#11)

## Scope
Viewport aspect/centering, cutout inset (SHORT_EDGES), rotation, resize. Owned file: crates/wineglass-android/src/display.rs.

## Files changed
- crates/wineglass-android/src/display.rs: reviewed the SHORT_EDGES code (correct: sets layoutInDisplayCutoutMode=1 via getAttributes/setAttributes after the system-UI flags; re-applicable on resume). Added pure `fit_viewport(surface, content, inset) -> FitRect` (integer aspect-fit, centred, optional unsafe inset, no div-by-zero) plus 8 unit tests.

## Commands run
- /tmp/wg-build.sh test -p wineglass-android --offline --locked --lib display -> BUILD FAILED in another agent's file: wineglass-host/src/app_storage/sandbox.rs:371 `Kind: Ord` not implemented (not mine).
- Fallback: extracted the pure fn + tests to /tmp/fit_test.rs, rustc --test.

## Test output
running 8 tests ... test result: ok. 8 passed; 0 failed (cases: same aspect fill, 4:3 pillarbox on 2340x1080, portrait content in landscape, portrait surface letterbox, 81px inset (x=81,w=2259,h=1042,y=19), symmetric bars <=1px, rotation axis swap, degenerate sizes).

## Measured evidence
Desktop unit maths only. NOT device-verified; no new CI APK was available. Note the 81px strip maths: 2340-2259=81, matching the cutout inset.

## Blockers
- wineglass-host sandbox.rs `Kind` missing Ord (owner of app_storage) breaks cargo test of wineglass-android on desktop.
- The actual viewport/aspect maths used for rendering and the live surface-size check in frame() live in wineglass-graphics / platform / renderer (not display.rs); I did not review or change them.

## Requested integration
- lifecycle_surface/renderer: where the guest picture is placed, call `crate::display::fit_viewport((surface_w, surface_h), (guest_w, guest_h), (0,0,0,0))` (or use its logic) so tests cover the production maths. On APPCMD resize/ConfigChanged (rotation), re-read ANativeWindow_getWidth/Height and resize the swapchain when different from the surface (as already added in frame()); also call `display::enter_fullscreen` again on resume and after orientation change.
- Add the 81px case as a regression: if window size != display size after enter_fullscreen, log both.

## Exact next step
Once CI APK is installed (under `flock /tmp/wg-phone.lock`), launch a guest, logcat "vulkan surface" for 2340x1080 on first launch and screenshot to confirm no left strip; rotate once for resize.
