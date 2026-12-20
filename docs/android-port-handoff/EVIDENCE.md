# Evidence

## Scope and before/after images

The current launcher-polish PNGs below are **desktop previews, not device
captures**. They are rendered from the checkout's real `launcher_ui.rs` and
`launcher/` modules at 1170x2532, ppp 3 (390x844 logical dp), through egui-wgpu,
reporting an NVIDIA GeForce RTX 2060 adapter. Only Android activity/log/JNI
boundaries are stubbed.

Before images are the same `preview_*` paths in commit `77aeee7`; after images
are the current working versions. No file is labelled `device_*`.

Current harness fixtures are synthetic zip/IPA test files with synthetic icons;
nothing in these images is a claim about a real installed app or measured app
performance. Where nine tiles are needed in three folders, four test bundles
are deliberately repeated. No IPA, Apple binary or secret is committed.

## Current screenshots

| File | Verified visual state |
| --- | --- |
| `agents/preview_library_1.png` | One app, a single folder section and a calm left-aligned 4-column grid. |
| `agents/preview_library_4.png` | Four centred 64 dp fixture icons, short centred labels, compact Import and aligned Settings gear. |
| `agents/preview_library_9.png` | Nine tiles in three folders; 12 dp row rhythm and 24 dp only between groups, no desktop folder path. |
| `agents/preview_settings_top.png` | Appearance, Folders (`Apps`/`Inbox` display names), Logs, About heading; 16 dp outer margins, 16 dp card padding, 52 dp rows. |
| `agents/preview_settings_bottom.png` | Wheel-scrolled settings bottom with About version and `preview` identity. Wheel capture is not a claim of working touch drag. |
| `agents/preview_logs.png` | Launcher log reached via the UI, real tail, Copy/Share/Refresh/Clear. |
| `agents/preview_logs_copy.png` | Copy notice; report records `action: copy 142 chars`. |
| `agents/preview_logs_clear.png` | Cleared log view; report records 35 bytes containing the confirmation line. |
| `agents/preview_app_sheet.png` | Visible, compact bottom sheet: real fixture bundle id/version, source, size, last opened, and Open/Hide side by side without scrolling. |
| `agents/preview_app_sheet_open.png` | End state after Open dismisses the sheet. Report records `action: launch <fixture path>`. |
| `agents/preview_app_sheet_hide.png` | End state after Hide removes one tile. Report records the hidden app and its fixture path. |

`agents/preview_evidence.log` records the final harness's screen geometry,
emitted actions and log sizes. Fixed-coordinate proof is supplemented by tests
which find actual painted text positions.

## Launcher interaction tests

In `crates/wineglass-android`:

```sh
CARGO_BUILD_JOBS=2 cargo test --offline --locked --manifest-path harness/Cargo.toml
```

Results:

- 8-module logic suite: **8 passed, 0 failed**.
- `launcher_ui` integration suite: **11 passed, 1 ignored, 0 failed**. The UI
  crate also includes the module's tests, so its 12 total tests comprise eight
  module tests and four UI-flow tests. The eight logic tests also run through
  the harness lib target; they are not 16 distinct behaviors.
- Open: found the visible action in the painted output, received
  `Launch(canonical IPA path)`, dismissed the sheet and persisted last-opened.
- Hide: removed and persisted the hidden app; recreating `LauncherUi` preserved
  hiding; Settings → Restore → Back returned the tile.
- Settings/log navigation and Clear: pass with real pointer events and an
  explicitly targeted egui wheel event.
- Touch drag: one deliberately ignored regression. Its unresolved reason and
  exact last failing assertion are in `BLOCKERS.md`; it must not be described
  as passing or as device tested.

Long-press tests advance real wall-clock time because current long-press
handling uses `Instant::now()`, not egui's logical input time.

## Android compile and link gate

Run in `crates/wineglass-android`:

```sh
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 \
  cargo ndk -t arm64-v8a -P 26 check --locked
```

Result: exit 0, `Finished dev profile [unoptimized + debuginfo] target(s)` in
2.56s on the cached final gate.

```sh
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 \
  cargo ndk -t arm64-v8a -P 26 build --locked
```

Result: exit 0, linked
`target/aarch64-linux-android/debug/libwineglass_android.so`, final cached
link 5.53s. No warnings originated in `launcher_ui.rs` or `launcher/*`.
Host/framework/appdata/logfile/renderer warnings were existing non-launcher
warnings. Report outputs are retained locally outside the repository during
this run; the commands above are the reproducers.

## Not evidenced here

- Device launch, Vulkan surface lifecycle, physical touch, AAudio, SAF import,
  Android clipboard/share, or actual guest app operation.
- Touch drag scrolling; wheel-based settings/log coverage is deliberately
  labelled precisely.
- A new CI release APK after this UI change. Prior packaging evidence is below
  for the older commit only.

## Earlier CI packaging result (older commit 009f968)

The Android workflow succeeded at
https://github.com/sebialex1/iComputer/actions/runs/50640525912, with artifact
`Wineglass-Android-arm64` (id 17370744986). Its downloaded debug APK passed
`apksigner verify --print-certs`; `aapt2 dump badging` reported package
`io.github.sebialex1.wineglass`, version 0.1.0, minSdk 26, targetSdk 34 and
a launchable `WineglassActivity`. The APK contained
`lib/arm64-v8a/libwineglass_android.so` and `classes.dex`.

This proves the older packaging pipeline only. It is not device verification or
proof of the current UI commit.

## Device evidence: S22 launch fix (2026-12-20)

Device: SM-S901B (Galaxy S22), Android 16, build `BP2A.250605.031.A3`,
GPU Samsung Xclipse 920, connected over adb, serial `R5CW10M42JP`.

Crash reproduced from the CI-signed arm64 release APK (the build the user
installed at 17:46):

```
E RustPanic: Error in Surface::configure: Validation Error
E RustPanic: Caused by:
E RustPanic:     `Surface` width and height must be within the maximum supported
               texture size. Requested was (1080, 2259), maximum extent for
               either dimension is 2048.
I ActivityManager: Process io.github.sebialex1.wineglass (pid 12760) has died: fg TOP
```

Cause: `crates/wineglass-android/src/renderer.rs` requested
`wgpu::Limits::downlevel_defaults()`, whose `max_texture_dimension_2d` is 2048,
then configured a 1080x2259 surface. Fix is described in DECISIONS.md.

After the fix, same device, release profile, local APK built from the fixed
source (`WINEGLASS_ANDROID_SO` packaging path, `scripts/build-apk.sh`):

```
$ adb install -r wineglass-android-arm64-debug.apk   -> Success
$ adb shell am start -W -n io.github.sebialex1.wineglass/.WineglassActivity
Status: ok   TotalTime: 208
$ adb shell pidof io.github.sebialex1.wineglass      -> 16845  (alive after 8s)
$ adb logcat -d | grep -i "RustPanic|signal 6|has died"  -> no wineglass match
```

Interaction checks on the device, all with the app process staying alive:

- Launcher paints: title `Library`, `Import`, settings gear, empty-state text.
  Screenshot: `agents/device_s22_launcher.png` (1080x2340 device capture).
- Tapping `Import` opens `com.android.documentsui/...PickActivity` — the SAF
  picker really starts, confirmed via `dumpsys window mCurrentFocus`, and the app
  log records `opening the system document picker for an IPA` then
  `import: file picker cancelled` when dismissed.
- Settings screen opens from the gear. Screenshot:
  `agents/device_s22_settings.png`.
- In-app Log screen renders live log content, with Copy / Share / Refresh /
  Clear, no terminal involved. Screenshot: `agents/device_s22_log.png`. Lines
  include `vulkan surface ready 1080x2259 Rgba8UnormSrgb` and the import flow
  above.
- Rotation: `user_rotation 1` then back to `0`; pid unchanged (16845) and no
  panic in logcat.

These are real device captures, not preview renders. They do not show a guest
app running: no IPA has been imported on the phone yet, so in-APK guest
rendering remains unproven (see BLOCKERS.md).

## 2026-12-20 — folder import, dedupe, notices

Device: SM-S901B (Galaxy S22), Android 16, Xclipse 920, serial R5CW10M42JP.

- Settings after picking `/sdcard/Ipa`: row reads `IPA folder — Ipa`, toggle `Check
  for new IPAs on resume` on, no drop-folder row. Screenshot kept in the session.
- Log after the pick: `import: folder Ipa copied 0 app(s), 0 file(s) skipped: no
  new .ipa files in that folder` then `library scanned: 2 bundle(s)`.
- Log after dropping a second copy and returning: `import: folder Ipa copied 1
  app(s), 0 file(s) skipped:` then `library scanned: 3 bundle(s) from 2 source
  folder(s)`.
- Log after the dedupe change, relaunch: `library: 2 duplicate bundle(s) hidden`
  and `library scanned: 1 bundle(s) from 1 source folder(s)`; the Library screen
  shows one Geometry tile.

## 2026-12-20 — builds

- `cargo ndk -t arm64-v8a -P 26 check --locked` (wineglass-android): clean.
- `cargo ndk -t arm64-v8a -P 26 build --release --locked`: success.
- `scripts/build-apk.sh`: `/tmp/apkrel/wineglass-android-arm64-debug.apk` (16M),
  `adb install -r` succeeded, app launched on the S22.
