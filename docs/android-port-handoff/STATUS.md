# Status

Updated after every meaningful step. Newest entry first.

## 2026-12-20 — session 1 (final state)

### Done and evidenced

- `android-port` pushed with the full port: launcher, guest runtime, AAudio sink,
  SAF import, packaging and CI. Head commit `009f968`.
- Android workflow succeeded on that commit:
  https://github.com/sebialex1/iComputer/actions/runs/50640525912
- Artifact `Wineglass-Android-arm64` (id 17370744986) downloaded and verified:
  signed APK, `sdkVersion 26`, `targetSdkVersion 34`, package
  `io.github.sebialex1.wineglass`, contains `lib/arm64-v8a/libwineglass_android.so`
  and `classes.dex`.
- Desktop CI succeeded: https://github.com/sebialex1/iComputer/actions/runs/50640525867
- Local `cargo test --locked --workspace`: exit 0, 24 suites ok.
- Launcher renders verified from real code and real IPAs; previews in
  `agents/preview_*.png`, including the in-app log viewer.

### Still unverified (not done)

- Install and run on a physical ARM64 device: no device and no usable emulator
  here. This covers the Vulkan surface at runtime, touch into a guest, AAudio
  playback, and the Java picker/clipboard/share callbacks.
- A guest app rendering in the APK with screenshot proof. Cannot be produced
  without the device above.
- Commit SHA in the About screen, runtime settings panel, and per-app data
  deletion are honest stubs or omissions; see `BLOCKERS.md`.

### Exact next command for whoever resumes

Install the CI artifact on an ARM64 phone and watch the in-app log viewer:

```sh
adb install -r wineglass-android-arm64-debug.apk
adb logcat -s wineglass:V
```

Then open Logs in the launcher and confirm the startup lines appear.

## 2026-12-20 — session 1 (earlier entries)

### Done

- Cloned the repo, verified HEAD `a164890`, created `android-port` from `main`.
- Created the Android host crate skeleton and the `EmbeddedShell` bridge in
  `wineglass-graphics`. Commit `9fdf601`. Desktop tests pass.
- Fixed host-layer defects: egui now receives the device pixel ratio through
  `ViewportInfo::native_pixels_per_point` (without it every phone drew UI at 1x),
  and egui repaint requests now re-arm the frame loop (otherwise glass
  animations froze between touches).
- Root-caused and fixed the API-level link failure: cargo-ndk defaults to API 21
  and `-laaudio` needs 26. Build with `-P 26`.
- Implemented SAF picker, clipboard and share at the JNI layer, including a Java
  `WineglassActivity extends NativeActivity` with `onActivityResult`. JNI symbols
  verified present in the built `.so` with `llvm-nm`.
- Added a pollable picker outcome (`intent::PickOutcome`, `intent::take_pick`) so
  the launcher can react to an asynchronous pick without blocking.
- Pushed `android-port` to GitHub.

- Wired the launcher's new host actions: `ImportIpa` calls `intent::pick_ipa`,
  `CopyText` and `ShareText` call the clipboard and share bridges, each logging
  the outcome, and the frame loop polls `intent::take_pick()` so the
  asynchronous picker result reaches `LauncherUi::pick_finished`. This closed the
  release-build `E0004` non-exhaustive-match error the guest stream reported.
- Whole-crate debug link green with `-P 26` (146 MB `.so`). Local release linking
  is delegated to CI after being killed under memory pressure.

### In progress

- `launcher_ui` stream: redesigned liquid-glass launcher, library, icons, log
  viewer, settings. Owns `src/launcher_ui.rs` and `src/launcher/`.
- `guest_runtime` stream: in-process guest execution and AAudio. Owns
  `src/guest.rs`, `src/audio.rs`, `wineglass-host/src/audio_aaudio.rs`, audio
  bridge routing.
- `android_build` stream: APK packaging script and the GitHub Actions workflow.
  Owns `.github/workflows/android.yml`, `scripts/`, `packaging/`, `docs/ANDROID.md`.

### Not started

- Manifest switch to `android:hasCode="true"` with
  `io.github.sebialex1.wineglass.WineglassActivity` (required for the Java SAF
  path; `android_build` owns it).
- Launcher wiring of import/copy/share actions through the host.
- CI run and artifact verification.
- Any device test.

### Exact next command

```sh
cd /home/mxxme/iComputer/crates/wineglass-android
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 \
  cargo ndk -t arm64-v8a -P 26 check --locked
```

If interrupted here: this is where work stopped. Re-read `BLOCKERS.md` before
changing build flags.
