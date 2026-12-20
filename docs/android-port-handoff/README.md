# Android port handoff

Resume here. This folder is the durable record of the Wineglass Android port:
if the session is interrupted, read this file, then `STATUS.md`.

## Current state in ten lines

1. Branch: `android-port`, pushed to GitHub, created from `main` at `a164890`.
2. The Android host crate `crates/wineglass-android` exists and is excluded from
   the workspace, so the desktop build and lockfile are untouched.
3. It cross-compiles for `aarch64-linux-android` and exports
   `ANativeActivity_onCreate`, `android_main` and four JNI callbacks.
4. Host layer (activity lifecycle, Vulkan surface, touch, egui paint) is written
   and compiles: `crates/wineglass-android/src/platform.rs`.
5. Launcher redesign is in progress by the `launcher_ui` stream.
6. Guest execution (interpreter in-process, AAudio) is in progress by the
   `guest_runtime` stream.
7. APK packaging and the GitHub Actions workflow are in progress by the
   `android_build` stream.
8. SAF IPA import, clipboard and share are implemented at the JNI layer and
   compile; not yet reachable from the launcher UI.
9. Desktop `cargo test --locked --workspace` passed after the graphics changes.
10. No APK has been built by CI yet, and no device test is possible in this
    environment (no Android device attached, x86_64 host).

## Important: build platform flag

The Android build must target API 26, not the cargo-ndk default of 21, because
`libaaudio.so` only exists from API 26. Without it the link fails with
`ld.lld: error: unable to find library -laaudio`.

```sh
cd crates/wineglass-android
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 \
  cargo ndk -t arm64-v8a -P 26 check --locked      # fast iteration
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 \
  cargo ndk -t arm64-v8a -P 26 build --locked      # link the .so
```

Keep local jobs at 2: this machine has 8 GB of RAM and parallel Rust builds
were destabilising each other.

## Next step

See `STATUS.md` for the exact next command and what is mid-flight.
