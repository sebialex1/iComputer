# Status

Updated after every meaningful step. Newest first.

## 2026-12-20 — launcher polish session

### Completed on `android-port`

- Kept the adapted desktop library/index/icon/prefs architecture; no new
  launcher framework or app-specific rendering branches.
- Library: quieter hierarchy, 64 dp default icons, centred single-line elided
  labels, 12 dp row spacing and 24 dp only between folder sections. The header
  retains a white Import action and a single Settings gear.
- Shared UI: neutral monochrome chrome, consistent 12 dp corner family, 16 dp
  content margins, 52 dp settings rows, hairline dividers and touch targets of
  at least 44 dp. Legacy accent preferences cannot tint chrome.
- App info: compact bottom sheet with bundle id/version, source, size and last
  opened. Open and Hide sit side by side outside the details scroll. The fake
  Clear data control was removed; no deletion API exists.
- Settings uses `Apps`/`Inbox` display names rather than exposing desktop or
  sandbox paths. The decorative folder glyph was removed from folder captions.
- About uses `build.rs` to embed the source's 12-character commit SHA. The
  desktop preview supplies `WINEGLASS_COMMIT=preview`, rather than pretending
  it was built as an Android revision.
- A reproducible host harness is now under
  `crates/wineglass-android/harness/`, with synthetic generated fixtures,
  synthetic RGB app icons and real egui input/action tests. It neither reads nor
  copies a downloaded IPA.

### Verified in this session

- `ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 cargo ndk -t arm64-v8a
  -P 26 check --locked`: pass.
- The equivalent debug `build --locked`: pass; built
  `target/aarch64-linux-android/debug/libwineglass_android.so`.
- Launcher warning check: no warnings from `launcher_ui.rs` or `launcher/*`.
  Other existing host/appdata/logfile/renderer warnings remain outside this
  launcher work.
- `cargo test --offline --locked`: the 8-module logic suite passes. The mixed
  UI suite reports 11 passed, 1 ignored, 0 failed. It includes four launcher
  flow tests, of which three pass and one touch-drag regression test is
  deliberately ignored pending the blocker below.
- Open emits the real `Launch(path)` action and records last-opened state; Hide
  removes the tile, persists, and can be restored from Settings and Back.
  Settings/log navigation and Clear are proven with egui pointer events plus a
  wheel event in the harness. Clear leaves the 35-byte confirmation log line.
- Full `preview_*` PNGs regenerated at 1170x2532 / ppp 3. See `EVIDENCE.md`.

### Still open — do not overclaim

- No Android device/emulator proof, no JNI SAF/clipboard/share proof, no new
  APK artifact or CI run for this UI commit.
- Touch dragging does not acquire egui scroll ownership in the focused harness.
  This is explicitly tracked in `BLOCKERS.md`; it is not fixed by the current
  visual pass or by capturing a wheel-scrolled Settings screenshot.
- Runtime display/audio/input/performance/compatibility/storage controls are
  omitted until their runtime owners supply real contracts. No fake controls.

### Exact next step if interrupted

Run the focused known-red regression against `touch_drag_scrolls_settings`
with `--ignored --nocapture`. Inspect why an egui `ScrollArea` receives
`is_decidedly_dragging=true` without acquiring `dragged_id`, using a minimal
same-version egui replay if necessary. Keep this test enabled (not ignored)
only once real pointer-move input scrolls the actual `LauncherUi`. Then refresh
Settings bottom capture with the corrected touch sequence.

After that, push this branch if not already pushed, let GitHub Actions build the
release APK, and perform the first ARM64 phone test. Capture `device_*`
screenshots; do not merge preview images with device claims.

## Earlier integration state

- `android-port` was initially split from `main` at `a164890`. The host crate is
  outside the desktop workspace and targets `aarch64-linux-android`, API 26.
- Host activity/lifecycle, Vulkan surface, touch bridge, egui paint, interpreter
  integration, AAudio, SAF and Java shims compile; runtime behavior on a phone
  is unverified.
- Prior commit `009f968` produced a signed arm64 CI APK (artifact id
  17370744986), package `io.github.sebialex1.wineglass`, SDK 26/target 34.
  Those packaging results do not certify this UI change.
- Local release linking previously exceeded the 8 GB host's resources. Keep
  release builds and APK packaging in GitHub Actions with two local build jobs
  maximum.
- The desktop launcher in `crates/wineglass-launcher/src/` was adapted rather
  than modified. The exact UI port boundary and the desktop-only incompatibilities
  are recorded in `agents/launcher_ui.md`.

## 2026-12-20 17:56 — device crash fixed (app opens on S22)

State: `android-port` head is `c7f48e7` plus a working-tree fix in
`crates/wineglass-android/src/renderer.rs` (uncommitted at time of writing;
committed immediately after this entry). Verified on a real phone over adb
(SM-S901B, Android 16, Xclipse 920): the app launches, the launcher paints, the
Import button opens the system document picker, Settings opens, and the in-app
Log screen lists real runtime lines including `vulkan surface ready 1080x2259`.
Rotation to landscape and back keeps the same pid alive.

Where the previous state stopped: the arm64 release APK aborted at launch with
`Surface::configure` validation error because the device requested limits capped
`max_texture_dimension_2d` at 2048. See BLOCKERS.md and DECISIONS.md.

Next step if resuming: nothing is known-broken at startup. Remaining gaps are
listed in BLOCKERS.md — the largest is that no IPA has been imported on a phone,
so guest-app rendering inside the APK is still unproven.

## 2026-12-20 19:35 — folder import, duplicate collapse, keyboard plumbing

State: working tree on `android-port` carries a large batch that is committed
right after this entry: folder-name display and dedupe in the Settings Folders
card, duplicate-install collapsing, the notice bar reduced to failures only, the
`INTERNET` permission, and the new soft-keyboard path (frameworks text-field
support, guest text command, Java input view, host keyboard sync).

Verified on the S22 this session:

- Picking a folder stores its name: the Folders row reads `Ipa` and the log
  records `import: folder Ipa copied 0 app(s) ... no new .ipa files in that
  folder`. The previous grey/blank screen after the picker is gone (font atlas is
  re-uploaded by resetting the egui context on surface re-creation).
- Resume auto-check works: dropping a second copy in the watched folder and
  returning to the app copied it (`import: folder Ipa copied 1 app(s)`), and the
  library rescan picked it up.
- Duplicate imports collapsed: two differently named copies of the same IPA used
  to render as two identical tiles; the scan now keeps one bundle per
  `CFBundleIdentifier` and logs `library: 2 duplicate bundle(s) hidden`.

Not verified on a device: the keyboard path. No imported app on the phone has
shown a UIKit text field yet, so the new code is only compile-checked. See
BLOCKERS.md.

Next step if resuming: find or build a guest that focuses a text field, confirm
the Android keyboard appears and that typed text reaches the field, then finish
the handoff notes for it.
