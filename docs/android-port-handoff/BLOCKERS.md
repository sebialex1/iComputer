## 2026-12-21 remaining blockers

- `guest_tcp_readiness.rs`: still an uncommitted experiment; its two failing
  poll-readiness tests are expected and the file is preserved untouched.
- `os_readlink.rs`: no guest VFS readlink path exists; paths resolve through
  guest open/stat only.
- `os_sem_wait_sem_post.rs`: no POSIX semaphore ABI; only a Mach semaphore park
  hook exists.
- `net/auth_basic.rs`: no credential source populates a credential store, so
  wiring it would answer zero challenges.
- `uikit_coregraphics_context_state.rs`, `uikit_coregraphics_gradients.rs`:
  the bitmap rasteriser applies no CTM, clip, line state or gradient painter,
  so handlers would accept input and change no pixel.
- `uikit_cabasicanimation.rs`: the scene conversion path takes no frame time
  and there is no CAAnimation dispatch.
- `uikit_uiwebview_load_request.rs`: no WebView object class, HTML engine or
  pump hook.
- `gles/glreadpixels_depth.rs`, `gles/gldrawarrays_instancing.rs`: no
  glReadPixels handler, no per-pixel depth storage, no instanced draw entry
  point or divisor state.
- Android `input_ime_action_key_handling`: no returnKeyType and no Return press
  delivery; `per-app_save_data_export`: no document-create intent and
  `external_root()` is None.
- Android crate has no test target: its modules are compile-checked only.
- Two isa differential modules remain rejected: the ABS/NEG module's own claim
  contradicts the decoder and LLVM, and the REV64/REV32 harness has defects
  that neither prove nor disprove the model.

# Blockers

## Open: current integration

### General CI remains red on guest readiness

`guest_poll_rejects_unmodeled_urgent_events_and_never_fakes_wait_timeouts`
fails on the base integration tree and on subsequent local experimental edits.
Mixed priority/terminal masks remain a contract to resolve against the existing
fixtures. An edit in `crates/wineglass-runtime/src/stubs/guest_tcp_readiness.rs`
is uncommitted, not tested green in a full suite and is NOT part of `13c32d3`.
Do not use the successful Android packaging run as evidence that the general
workspace suite passes.

The existing `guest_tcp_readiness.rs` test should be audited together with the
`select`/`poll` ownership model in T019; it is not a license to fabricate
priority, hangup, error or invalid-descriptor results. The exact current
local diff must not be committed until the full suite validates it.

### CI artifact download authorization (device verification)

The S22 serial R5CW10M42JP is currently attached through adb, but this APK
cannot be retrieved by an unauthenticated request:
`GET https://api.github.com/repos/sebialex1/iComputer/actions/artifacts/17388563019/zip`
returned HTTP 401. Artifact ID 17389036226 for 13c32d3 likewise needs a separate
credential. The supplied `~/.config/opencode/secrets/github_pat` is push-only;
do NOT use it as a bearer token to download artifacts. Current code therefore
has no installed-device evidence for GD online Featured, home/resume viewport,
or launcher/settings/logs.

Obtain an authorized artifact-download path or a separately supplied fresh APK.
Do not substitute the old installed build; it predates the integrated commits.

### Dense swarm inventory not integrated

Use `INTEGRATION_REVIEW_2026-12-20.md`. Most untracked modules are standalone
models needing owner, dispatch, scheduling or device integration, not working
guest APIs. The unchecked GL/UI set has invalid syntax
(`gles/scissor_test.rs` observed `px < self.y bool`). Registering groups of them
is rejected. No inventory was deleted. Most Foundation reports beyond the
integrated six still need one-module compile and state-ownership review.

## Open

### Touch drag does not scroll the launcher pages in the focused harness

- The reproducible test is `touch_drag_scrolls_settings` in
  `crates/wineglass-android/harness/src/ui_tests.rs`. It is currently marked
  ignored, not passing.
- With four fixture-hidden apps, opening Settings by its real gear response
  succeeds. A press followed by incremental upward pointer moves leaves the
  section marker at `y=550.1666` before and after the drag; its last failing
  assertion requires the marker to move at least 100 dp.
- During the isolated trace, egui reported `is_decidedly_dragging=true`, while
  `ctx.dragged_id()` did not acquire the scroll area. An explicitly targeted
  egui wheel event does scroll, proving the page has overflow and can paint its
  bottom sections. This has **not** been proven on Android touch hardware and
  does not establish whether the defect is only in input replay or shared egui
  interaction logic.
- Owner: `launcher_ui`. Next isolate a minimal egui 0.28 replay and inspect
  `ScrollArea` hit registration across the launcher's settling passes. Correct
  the real input behavior, un-ignore the test, and only then switch the PNG
  capture from wheel to touch drag. Do not add a separate cosmetic scrollbar or
  delete the test to hide this blocker.

### No Android device or ARM64 emulator proof

This workstation has the Android NDK, but no attached device, AVD, system image
or `adb` target. It is an x86_64 host and cannot execute the arm64 guest library
natively. A preview PNG must never be described as a device screenshot.

**Proof and plan:** obtain an ARM64 phone with `adb`, install the signed CI APK,
open Logs and verify activity startup before testing import, touch, guest audio
and app actions. Capture those observations with `device_*` PNGs. The previous
CI artifact proves packaging of that older commit only; it is not a device test
and additional verification is required for the current UI commit.

### Per-app data deletion has no storage contract

There is no guest per-app data root or removal API. The old `Clear data` button
only logged a notice, saying it had not performed deletion.

**Change:** the fake control is removed. No data erasure is claimed.

**Owner and plan:** `guest_runtime` owns defining a bundle-ID-scoped data
location and lifecycle semantics, including stopping a running session before
deletion. Add size enumeration and a narrow host action. `launcher_ui` may then
add confirmation, real byte counts and deletion. The control must never remove
the imported IPA.

### Runtime settings are omitted, not faked

The UI has no host contract or implemented behavior to honestly offer these
controls:

- Display scale, fit, rotation and status bar: `platform.rs` and the guest
  surface geometry need explicit mode preferences. Owner: host/platform.
- Audio enable state or volume: the current guest audio bridge has no
  persistent launcher-facing control or verified playback behavior. Owner:
  `guest_runtime`, through `wineglass-host/src/audio_aaudio.rs` and session
  lifecycle.
- Input: touch translation is owned by `platform.rs`; no guest calibration or
  controller mapping contract exists. Owner: host/platform.
- Performance or frame cap: guest execution budgets and the host presentation
  loop need a bounded, persistent control. Owner: `guest_runtime`/platform.
- Compatibility diagnostics and automatic missing-API stubs: the loader needs
  a validated diagnostic/export policy. A toggle cannot invent missing stubs.
  Owner: `guest_runtime` and framework stub owners.
- Storage cache/data sizes and deletion: no guest storage accounting or
  deletion contract exists; see the per-app data blocker above. Owner:
  `guest_runtime` first, then launcher settings.

Implement the persistence and behavior first, then expose a single settings
row through an explicit host action. Empty or diagnostic-only settings screens
should not be added.

### Source folder add/remove not available

`intent.rs` offers an IPA picker, not an Android document-tree picker. Adding
one requires `ACTION_OPEN_DOCUMENT_TREE`, persisted URI permission, an index of
providers and controlled revocation. Owners: Android intent integration and
library indexing. Until then, only the real `apps` and `import` roots are shown.

### Android-specific host behavior is unverified

Offscreen tests can verify that the UI emitted `ImportIpa`, `Launch`, `CopyText`
and `ShareText`. They cannot prove a copy reached the system clipboard, that a
provider URI imported, or that the Android share sheet opened. These need the
device test above.

### Visual preview scripts require coordinates appropriate to the layout

Pointer-based PNG scripts must be updated after deliberate layout changes. A
PNG remaining on the old page is not by itself proof that a control failed.
Assertions must use the actual final widget coordinates and retained persisted
state. The reproducible harness is in
`crates/wineglass-android/harness/`; its README notes this explicitly.

## Resolved

### AAudio API link

Build with API 26 (`cargo ndk -t arm64-v8a -P 26`); Android's `libaaudio.so`
is unavailable at cargo-ndk's API 21 default. The manifest minimum matches.

### Local release link memory

Do not build the release APK on this 8 GB workstation. Local verification uses
at most two Rust jobs and a debug check/link. The release APK belongs in GitHub
Actions.

### Commit identity for About

`crates/wineglass-android/build.rs` supplies a 12-character SHA via Cargo's
build environment, using an explicit `WINEGLASS_COMMIT` override when provided.
The desktop-only preview harness must supply `WINEGLASS_COMMIT=preview` because
it intentionally compiles the UI module outside the Android crate's Cargo
package. Without any identity it says `unavailable`, not `not embedded`.

## Resolved 2026-12-20: app closed immediately at launch on a real phone

- Symptom reported by the user: the APK "doesn't even open" on a Galaxy S22
  running Android 16.
- Exact error, from logcat on that device: `RustPanic: Error in
  Surface::configure: Validation Error ... Requested was (1080, 2259), maximum
  extent for either dimension is 2048.` The process died in the foreground
  immediately after.
- Cause: the Android renderer requested `wgpu::Limits::downlevel_defaults()`,
  capping texture size at 2048, then configured the full-screen surface. wgpu
  panics on that validation failure and the panic aborts the process.
- Fix: `crates/wineglass-android/src/renderer.rs` now takes resolution limits
  from the adapter, clamps the configured size to the device maximum, and
  returns an error instead of indexing an empty format list.
- Verified on the same S22: app launches, launcher paints, Import opens the
  system picker, Settings and the in-app Log screen work, rotation survives.
  Evidence and screenshots in EVIDENCE.md.
- Still open from this area: no IPA has been imported on the device, so guest
  app rendering inside the APK has not been observed on hardware. That is the
  next real gap, not a startup bug.
- Dev caveat: debug-profile builds abort earlier, inside `android-activity`'s
  glue, on a `from_raw_parts` precondition check. Use release for device tests.

## Soft keyboard is unverified on device

The whole path compiles and is wired (guest focus -> `wants_keyboard` -> Java
`showKeyboard` -> hidden `EditText` -> `nativeKeyboardText` -> `Command::Text` ->
focused `ViewState`), but no installed app has focused a UIKit text field yet, so
nothing has exercised the Android keyboard on hardware. The frameworks side also
does not call a guest `UITextFieldDelegate`; text lands in the view state, which
is what `.text` returns. Treat typing in a real app as untested until a guest that
shows a text field is available.

## Guest networking needs a device check

`android.permission.INTERNET` was missing from the manifest and is now declared.
Nothing has confirmed an actual guest connection succeeding on the phone; the log
shows the same network stubs as desktop but no live request has been observed.
