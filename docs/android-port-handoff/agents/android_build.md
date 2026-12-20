# Android build system handoff

Date: 2026-12-20. Branch `android-port`, based on checkpoint `9fdf601`. Nothing was
committed; the working tree holds these changes.

## Files changed or created

- `.github/workflows/android.yml` (new) — CI that builds and uploads the APK.
- `scripts/build-apk.sh` (new) — local and CI build: Rust library, Java dex, packaging,
  signing, self-verification.
- `docs/ANDROID.md` (new) — what the APK is, local build, workflow, install, limits.
- `crates/wineglass-android/packaging/AndroidManifest.xml` (new) — package
  `io.github.sebialex1.wineglass`, activity
  `io.github.sebialex1.wineglass.WineglassActivity`, `android:hasCode="true"`,
  `android.app.lib_name=wineglass_android`, no permissions.
- `crates/wineglass-android/packaging/res/values/styles.xml` (new) — fullscreen dark
  theme `WineglassTheme` (parent `@android:style/Theme.NoTitleBar.Fullscreen`, black
  window background).
- `docs/android-port-handoff/agents/android_build.md` (this file).

No Cargo.toml, no `src/*.rs`, no other workflow was touched.

## Toolchain used locally

The machine had only Java 8 and no Android SDK build-tools, so both were bootstrapped
into the home directory:

- JDK 17 (Temurin 17.0.21.1+2) at `/home/mxxme/jdk/jdk-17.0.21.1+2`, from
  `https://api.adoptium.net/v3/binary/latest/17/ga/linux/x64/jdk/hotspot/normal/eclipse`.
  Required because `sdkmanager` refuses Java 8.
- Android SDK at `/home/mxxme/android-sdk`, command-line tools
  `commandlinetools-linux-11076708_latest.zip`, then
  `sdkmanager "build-tools;34.0.0" "platforms;android-34"` (licenses accepted).
- NDK r30 at `/opt/android-ndk` (pre-existing), `cargo-ndk 4.1.2`, `rustc 1.100.1`.

## Commands and results

Full build, exactly what the script runs (backgrounded, `CARGO_BUILD_JOBS=2` as
requested because of the 8 GB machine):

```sh
cd /home/mxxme/iComputer
export ANDROID_HOME=/home/mxxme/android-sdk
export ANDROID_NDK_HOME=/opt/android-ndk
export JAVA_HOME=/home/mxxme/jdk/jdk-17.0.21.1+2
export PATH="$JAVA_HOME/bin:$PATH"
export CARGO_BUILD_JOBS=2
./scripts/build-apk.sh
```

Result: exit 0. The relevant log lines:

```
==> Building libwineglass_android.so for arm64-v8a, NDK platform 26 (release)
    Building arm64-v8a (aarch64-linux-android)
    Finished `release` profile [optimized] target(s) in 2m 41s
==> Compiling Java (1 source files)
==> Converting 4 class files to classes.dex
==> Compiling resources
==> Linking the APK (minSdk 26, targetSdk 34)
==> Packaging libwineglass_android.so and classes.dex
==> Aligning
==> Signing
==> Verifying signature
==> Inspecting package metadata
==> APK: /home/mxxme/iComputer/crates/wineglass-android/target/apk/wineglass-android-arm64-debug.apk (16M)
```

The underlying Rust invocation inside the script is:

```sh
cd crates/wineglass-android
ANDROID_NDK_HOME=/opt/android-ndk cargo ndk -t arm64-v8a -P 26 build --release --locked
```

The `-P 26` is required: with cargo-ndk's default platform 21 the link failed with
`ld.lld: error: unable to find library -laaudio` (AAudio backend). After adding
`-P 26` the link succeeds. The manifest `minSdkVersion` is 26 to match.

Output library:

```
-rwxr-xr-x 16688416 crates/wineglass-android/target/aarch64-linux-android/release/libwineglass_android.so
ELF 64-bit LSB shared object, ARM aarch64, version 1 (SYSV), dynamically linked,
for Android 26, built by NDK r30 (16248370), not stripped
```

Output APK: `crates/wineglass-android/target/apk/wineglass-android-arm64-debug.apk`,
16 708 070 bytes.

## What the APK contains

`python3` listing of the zip entries:

```
AndroidManifest.xml                           compress=8 size=2480
resources.arsc                                compress=0 size=600
lib/arm64-v8a/libwineglass_android.so         compress=0 size=16688416
classes.dex                                   compress=8 size=9212
META-INF/ANDROIDD.SF                          compress=8 size=521
META-INF/ANDROIDD.RSA                         compress=8 size=1235
META-INF/MANIFEST.MF                          compress=8 size=394
```

The library is stored uncompressed so `zipalign -p 4` can page-align it; the dex is
deflated. Signature files come from `apksigner`.

`apksigner verify --print-certs`:

```
Signer #1 certificate DN: CN=Wineglass Debug, O=Wineglass, C=US
Signer #1 certificate SHA-256 digest: 06f7271cd22b8f8f83e44aac5abb6f987d006d7cac640e6e7631d22faf83257b
Signer #1 certificate SHA-1 digest: 7b85b1eebf099b20f0761dea1ded25a925efcfd6
Signer #1 certificate MD5 digest: ad4394e72a1a41853b99aebb091e00ee
```

`aapt2 dump badging` (relevant lines):

```
package: name='io.github.sebialex1.wineglass' versionCode='1' versionName='0.1.0' platformBuildVersionName='14' platformBuildVersionCode='34' compileSdkVersion='34' compileSdkVersionCodename='14'
sdkVersion:'26'
targetSdkVersion:'34'
application-label:'Wineglass'
launchable-activity: name='io.github.sebialex1.wineglass.WineglassActivity'  label='Wineglass' icon=''
native-code: 'arm64-v8a'
```

No `uses-permission` line appears in badging, which confirms the APK requests neither
storage nor `INTERNET`. There is no application icon: `application: label='Wineglass'
icon=''`, so launchers show the platform default.

The script enforces all of this: after signing it greps its own `aapt2 dump badging`
output for the package name, the launchable activity, `sdkVersion:'26'`,
`targetSdkVersion:'34'` and `native-code: 'arm64-v8a'`, and dies if any is missing.
`apksigner verify` is also a hard failure.

## What is verified and what is not

Verified locally:

- Release `.so` builds for `aarch64-linux-android` at NDK platform 26 with `--locked`.
- Java activity compiles against `platforms/android-34/android.jar` with `javac
  -source 8 -target 8 -bootclasspath`, and `d8 --min-api 26` produces a 9 212-byte
  `classes.dex` at the APK root.
- APK links, aligns, signs, and passes both `apksigner verify` and the badging checks
  above, with the real release library inside.
- Packaging was also proven earlier with the debug `.so` via
  `WINEGLASS_ANDROID_SO=...target/aarch64-linux-android/debug/libwineglass_android.so`,
  which produced the same manifest/dex/badging results.
- Error paths behave: with `ANDROID_HOME` pointing at an empty directory the script
  exits 1 with `error: aapt2 not found at .../build-tools/34.0.0/aapt2; install it
  with: sdkmanager "build-tools;34.0.0" (or run with WINEGLASS_BOOTSTRAP_SDK=1)`, and
  with no `ANDROID_HOME`/`ANDROID_SDK_ROOT` it exits 1 with `error: no Android SDK
  found: set ANDROID_HOME or ANDROID_SDK_ROOT to an SDK root`.
- `.github/workflows/android.yml` parses as YAML:
  `python3 -c "import yaml; yaml.safe_load(open('.github/workflows/android.yml'))"`
  completed without error (PyYAML is available at /usr/bin/python3).

Not verified:

- The workflow has never run on GitHub Actions. Step logic was reviewed and the pinned
  action SHAs were resolved through the GitHub API (`upload-artifact` v4.6.2 =
  `ea165f8d65b6e75b540449e92b4886f43607fa02`, `actions/cache` v4.3.0 =
  `0057852bfaa89a56745cba8c7296529d2fc39830`, `rust-cache` v2.9.3 and `checkout` v6.0.2
  match the SHAs already used in `ci.yml`), but a real run is the first true test. In
  particular `ndk;27.2.12479018` exists in the sdkmanager repository (confirmed via
  `sdkmanager --list` locally), yet the CI NDK version differs from local r30.
- The APK was never installed on a device or emulator here. Nothing was run on Android,
  so runtime behaviour (Vulkan surface, NativeActivity start, the Java picker) is
  unverified. Packaging correctness is what these checks establish.
- `WINEGLASS_BOOTSTRAP_SDK=1` was not exercised end to end (it would have re-downloaded
  build-tools and platform). The sdkmanager invocations it uses are the same ones that
  succeeded during the manual bootstrap.

## Workflow design

`.github/workflows/android.yml`:

- Triggers: `push` to `android-port`, plus `workflow_dispatch`. `permissions: contents:
  read`. Single job, `ubuntu-24.04`, `timeout-minutes: 60`, no matrix.
- Steps: pinned `actions/checkout`; `rustup toolchain install 1.100.0 --profile minimal
  --target aarch64-linux-android` (same `RUSTUP_TOOLCHAIN` pin as `ci.yml`);
  `Swatinem/rust-cache` with `prefix-key: icomputer-android-v1`,
  `cache-workspace-crates: 'false'`, `cache-bin: 'false'`, `cache-on-failure: 'false'`
  and `crates/wineglass-android -> target` as the only workspace; `cargo install
  cargo-ndk --locked --version 4.1.2`; `java -version` for diagnostics; a step that
  records `$ANDROID_HOME` as `ANDROID_SDK_DIR` and exposes it as a step output;
  `actions/cache` for `$ANDROID_SDK_DIR/ndk/$ANDROID_NDK_VERSION` keyed on the runner
  OS and NDK version; `sdkmanager` installing `platforms;android-34`,
  `build-tools;34.0.0`, `ndk;27.2.12479018`; `./scripts/build-apk.sh`; and
  `actions/upload-artifact` with name `Wineglass-Android-arm64`, the APK path as the
  only file, `if-no-files-found: error`, 14-day retention.
- `-P 26` lives in the script, so the workflow inherits it; minSdk 26 is asserted by the
  script's own badging check.
- `yes | sdkmanager --licenses` is followed by `|| true` so a SIGPIPE on `yes` under
  `set -o pipefail` cannot fail the step; the install that follows is the real gate.

## Notes for whoever builds next

- `crates/wineglass-android/target/` holds the APK, the intermediate unsigned/aligned
  APKs, the staging directory and the generated debug keystore
  (`target/android-certs/wineglass-debug.keystore`, password `android`, alias
  `androiddebugkey`). Deleting `target/` only costs a rebuild plus a new debug key.
- Two concurrent cargo builds in this crate block on the target directory file lock; one
  waits for the other rather than corrupting anything.
- During this task the crate's source changed twice under me (a missing `flate2`/
  `crc32fast` dependency in `Cargo.toml`, then a non-exhaustive `Action` match in
  `src/platform.rs`). Both were resolved by the owning stream; the final full build
  above is against the current tree.
