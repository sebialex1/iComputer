# Status

Updated after every meaningful step. Newest entry first.

## 2026-12-20 — session 1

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
