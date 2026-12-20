# Blockers

Exact errors, what was tried, what remains. No vague "stuck" claims.

## Resolved

### `ld.lld: error: unable to find library -laaudio`

- Cause: `cargo-ndk` defaults to `--platform 21`, and `libaaudio.so` ships only
  from API 26. The AAudio backend cannot link at API 21.
- Fix: build with `-P 26`. Verified that
  `$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/sysroot/usr/lib/aarch64-linux-android/26/libaaudio.so`
  exists, and that the 21 directory does not provide it.
- Consequence: the APK `minSdkVersion` must be 26, matching the Rust target.

### Local `--release` link killed under memory pressure

- Symptom: `cargo ndk -t arm64-v8a -P 26 build --release --locked` exited 143 with
  no release `.so` produced. `free -g` afterwards showed 7 GB total, ~1 GB
  available, no rustc running; several streams were compiling at once.
- Decision: do not fight for a local release link. Release is built in GitHub
  Actions, which is also where the deliverable APK comes from. Debug link green
  is the local gate.

## Open

### No Android device and no arm64 emulator on this host

- Evidence: `adb devices` lists no devices. The host is x86_64, so an ARM64
  system image would run only under full CPU emulation, and modern Android
  x86_64 system images do not provide ARM translation (libhoudini was dropped
  after early API levels), so the arm64 `.so` would not load.
- Effect: install-on-phone, real touch, real audio and a real on-device
  screenshot cannot be produced from this environment.
- What is being done instead: build the APK in CI, verify its structure with
  `aapt2`/`apksigner`, verify the launcher visually from an offscreen desktop
  render of the same UI code, and state plainly in the final report which claims
  are unverified. Never claim a device test that did not happen.

### Device test is unverified for the Java SAF path

- The Java compiles against `android-34/android.jar`, the JNI symbols are in the
  built `.so`, and names and signatures match on both sides, but a provider
  returning a `Uri` and the copy landing in the import folder can only be
  confirmed on a device.
