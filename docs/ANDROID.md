# Wineglass on Android

Wineglass runs on Android as one app built from a Rust shared library and a very small
amount of Java. `libwineglass_android.so` does the work and is loaded through the
`android.app.lib_name` meta-data of a `NativeActivity`; the activity class itself,
`io.github.sebialex1.wineglass.WineglassActivity`, is a Java subclass that only owns the
pieces the platform will not hand to native code: the Storage Access Framework document
picker, the clipboard and the share sheet. There is no Gradle build, no AndroidX, and no
`cargo-apk`; a shell script drives `aapt2`, `javac`, `d8`, `zipalign` and `apksigner`.

What it does on a device is what the desktop build does: it runs the Wineglass launcher
and the Mach-O runtime on top of a Vulkan surface. It does not emulate an iPhone, does
not boot iOS, and does not decrypt anything. No Apple binaries, firmware images or DRM
keys are part of this repository or of the APK.

## Requirements

- An Android 8.0 (API 26) or newer device with a 64-bit ARM CPU (`arm64-v8a`).
- A Vulkan-capable GPU and driver. The app renders through wgpu's Vulkan backend.
- For building: Rust stable with the `aarch64-linux-android` target, `cargo-ndk` 4.x,
  a JDK with `javac` (for the activity, `keytool` and `apksigner`), Android SDK
  build-tools 34.0.0, platform `android-34`, and an Android NDK.

There is no x86/x86_64 build and no 32-bit ARM build. The port runs Android apps on
Android; it does not run on iOS devices.

The Rust code is built for NDK platform 26 (`cargo ndk -P 26`) because the AAudio
backend links `-laaudio`, which the NDK only ships from API 26. The manifest's
`minSdkVersion` is 26 for the same reason.

## Build locally

The script reads the SDK from `ANDROID_HOME` or `ANDROID_SDK_ROOT` and the NDK from
`ANDROID_NDK_HOME`. It needs `build-tools;34.0.0` and `platforms;android-34` installed.
If they are missing it stops with an error, unless you opt into installing them:

```sh
export ANDROID_HOME="$HOME/Android/Sdk"
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/27.2.12479018"

# One-time, only if the SDK packages are missing:
sdkmanager --sdk_root="$ANDROID_HOME" "build-tools;34.0.0" "platforms;android-34"

./scripts/build-apk.sh
```

Set `WINEGLASS_BOOTSTRAP_SDK=1` to let the script run `sdkmanager` itself instead of
failing on missing packages. `WINEGLASS_APK_DIR` changes the output directory and
`WINEGLASS_ANDROID_SO` packages a prebuilt library, which is useful when the Rust build
is already cached elsewhere.

The script builds the library with `cargo ndk -t arm64-v8a -P 26 build --release
--locked`, compiles the Java activity with `javac` against `android.jar` and converts it
with `d8` to a `classes.dex` at the APK root, links manifest and resources with `aapt2`,
adds the library uncompressed, aligns it with `zipalign -p`, signs with a debug keystore
generated on first use under `crates/wineglass-android/target/android-certs/`, and then
verifies its own output with `apksigner verify` and `aapt2 dump badging`. Any mismatch in
package name, launchable activity, SDK levels or native ABI fails the build.

Output: `crates/wineglass-android/target/apk/wineglass-android-arm64-debug.apk`.

You can repeat the checks by hand:

```sh
"$ANDROID_HOME"/build-tools/34.0.0/apksigner verify --print-certs \
  crates/wineglass-android/target/apk/wineglass-android-arm64-debug.apk
"$ANDROID_HOME"/build-tools/34.0.0/aapt2 dump badging \
  crates/wineglass-android/target/apk/wineglass-android-arm64-debug.apk
```

## The workflow

`.github/workflows/android.yml` runs on every push to `android-port` and on manual
dispatch. It installs Rust stable with the Android target, `cargo-ndk`, the SDK
platform, build-tools and NDK, runs `scripts/build-apk.sh`, and uploads the result as
the `Wineglass-Android-arm64` artifact (kept 14 days). The workflow has read-only
repository permissions and does not publish or sign with a release key.

## Installing

With a USB-connected device and USB debugging enabled:

```sh
adb install -r crates/wineglass-android/target/apk/wineglass-android-arm64-debug.apk
```

Or copy the APK to the device and open it, allowing installs from unknown sources for
the file manager you use.

The APK is signed with a generated debug key, not a release key. Installing over a build
signed by a different key fails with `INSTALL_FAILED_UPDATE_INCOMPATIBLE`; uninstall the
previous copy first.

## Permissions and privacy

The app requests no storage permission and no `INTERNET` permission. Importing an IPA
goes through the system document picker and copies the chosen file into the app's own
`files/import` directory, which needs no permission and survives the provider revoking
access. Nothing outside the app's directories is written.

## Limitations

- Debug signing only. There is no release keystore, no Play Store bundle, and no AAB.
- `arm64-v8a` only.
- No Vulkan fallback: devices whose driver lacks working Vulkan will fail to start.
- The Android port shares the runtime with the desktop build, so it has the same
  compatibility limits. See [COMPATIBILITY.md](COMPATIBILITY.md).
