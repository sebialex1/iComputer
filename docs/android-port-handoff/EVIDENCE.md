# Evidence

## CI: both workflows green on the final code (commit 009f968)

- Android workflow run (success):
  https://github.com/sebialex1/iComputer/actions/runs/50640525912
- Desktop CI run (success, includes the formatting and test gates):
  https://github.com/sebialex1/iComputer/actions/runs/50640525867
- Artifact: name `Wineglass-Android-arm64`, artifact id 17370744986,
  5,958,881 bytes, not expired.

## Artifact verified by the orchestrator after download

Downloaded the artifact from the run above and inspected it:

```
unzip -l Wineglass-Android-arm64.zip
  16716262  wineglass-android-arm64-debug.apk

apksigner verify --print-certs wineglass-android-arm64-debug.apk
  Signer #1 certificate DN: CN=Wineglass Debug, O=Wineglass, C=US
  (verify passed)

aapt2 dump badging wineglass-android-arm64-debug.apk
  package: name='io.github.sebialex1.wineglass' versionCode='1' versionName='0.1.0'
  sdkVersion:'26'
  targetSdkVersion:'34'
  application-label:'Wineglass'

unzip -l wineglass-android-arm64-debug.apk
  16699520  lib/arm64-v8a/libwineglass_android.so
      9212  classes.dex
```

So the artifact contains an installable, signed arm64 APK with the runtime
library and the Java shim, built entirely in CI.

## Desktop test gate (local, on the integrated tree)

```
cargo test --locked --workspace
```
Result: exit 0, 24 suites reporting `test result: ok`, zero failures. The same
gate passes in the desktop CI run listed above.

## Launcher render previews

Rendered offscreen from the real launcher code at 1170x2532, ppp 3.0, with real
IPA bundles read from this machine. These are previews of the UI, NOT device
screenshots; see BLOCKERS.md.

| File | Shows |
| --- | --- |
| `agents/preview_library_9.png` | Library, three source folders, real icons (Block Drop, Delta, Geometry Dash, WHITE ALBUM 2), left-aligned 4-column grid, elided labels |
| `agents/preview_library_1.png`, `preview_library_4.png` | Same library with fewer bundles |
| `agents/preview_settings_top.png`, `preview_settings_bottom.png` | Appearance (icon size, grid), Folders, Logs, About |
| `agents/preview_log_viewer.png` | In-app log viewer with Copy, Share, Refresh, Clear and real log lines |
| `agents/preview_log_copy.png`, `preview_log_clear.png` | Copy notice, cleared state |
| `agents/preview_app_info.png` | App sheet with real bundle id, version and size |

Note: only four distinct IPA bundles exist on this machine, so the 9-tile shot
reuses them across three folders via hard links, as disclosed by the launcher
stream.


Facts with commands and outputs. Newest first. No claim here without an artefact
or a command that produced it.

## Branch

- `android-port` pushed: https://github.com/sebialex1/iComputer/tree/android-port
- Base: `main` at `a164890`.
- Commit `9fdf601` — Android host crate skeleton and embedded shell hook.

## Desktop regression

```
cd /home/mxxme/iComputer && cargo test --locked --workspace
```
Result: exit 0. All reported suites finished `test result: ok`, no failures.

## Signed APK built locally (structure verified)

`scripts/build-apk.sh` produced
`crates/wineglass-android/target/apk/wineglass-android-arm64-debug.apk`
(146,125,286 bytes) with aapt2, d8, zipalign and apksigner — no Gradle.

Verified independently by the orchestrator:

```
aapt2 dump badging wineglass-android-arm64-debug.apk
  package: name='io.github.sebialex1.wineglass' versionCode='1' versionName='0.1.0'
  sdkVersion:'26'
  targetSdkVersion:'34'
  application-label:'Wineglass'
  launchable-activity: name='io.github.sebialex1.wineglass.WineglassActivity'

apksigner verify --print-certs ...
  Signer #1 certificate DN: CN=Wineglass Debug, O=Wineglass, C=US
  (verify passed, no errors)

unzip -l ...
  146108320  lib/arm64-v8a/libwineglass_android.so
       9212  classes.dex
     2480  AndroidManifest.xml
```

Note: this APK was built at 16:31, before the 16:38 host fix that wired the
import/clipboard/share actions into `platform.rs`, so it proves the packaging
pipeline and APK structure, not the final code. The final artifact comes from CI.

## Android debug link (whole crate, after wiring import/clipboard/share)

```
cd crates/wineglass-android
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 \
  cargo ndk -t arm64-v8a -P 26 build --locked
```
Result: exit 0. Produced
`crates/wineglass-android/target/aarch64-linux-android/debug/libwineglass_android.so`
at 16:38, 146,687,376 bytes. Warnings only (pre-existing unused imports in
`wineglass-host`, dead-code seams); no errors.

Caveat recorded from the `guest_runtime` stream and confirmed here: a green
`cargo check` can come from a stale fingerprint while `build` fails on the same
tree, so only the `build` result counts as proof the crate compiles and links.

Local `--release` linking was attempted and was killed under memory pressure on
this 8 GB machine (no release `.so` produced, no rustc alive afterwards, only
~1 GB RAM available). Release compilation is deliberately delegated to GitHub
Actions, per instruction not to build release APKs locally.

## Android cross-compile

`cargo ndk -t arm64-v8a -P 26 check --locked` (CARGO_BUILD_JOBS=2) — exit 0 after
the AAudio platform fix: `Finished dev profile ... in 2m 28s`, warnings only
(unused `clear_color`, unused `Path` imports, dead-code seams not yet wired).
This is the fast local iteration command; full local release builds are
deliberately left to CI on the 8 GB machine.


Earlier successful link, before the AAudio change (debug profile):

```
cargo ndk -t arm64-v8a build
```
produced `crates/wineglass-android/target/aarch64-linux-android/debug/libwineglass_android.so`.

Symbol check on that `.so`:

```
llvm-nm -D --defined-only .../libwineglass_android.so | grep -Ei "ANativeActivity_onCreate|android_main|Java_"
000000000162aa8c T ANativeActivity_onCreate
0000000000811d94 T Java_io_github_sebialex1_wineglass_WineglassActivity_nativePickError
0000000000811f9c T Java_io_github_sebialex1_wineglass_WineglassActivity_nativePickResult
00000000008122ec T Java_io_github_sebialex1_wineglass_WineglassActivity_nativeShareError
00000000008124f4 T Java_io_github_sebialex1_wineglass_WineglassActivity_nativeShareResult
0000000000810550 T android_main
```

## AAudio link failure (resolved)

```
ld.lld: error: unable to find library -laaudio
clang: error: linker command failed with exit code 1
```
Cause: cargo-ndk default platform 21, `libaaudio.so` only present from API 26.
`.../sysroot/usr/lib/aarch64-linux-android/26/libaaudio.so` exists. Fix: `-P 26`.

## Java SAF shim

```
javac -source 8 -target 8 -cp <sdk>/platforms/android-34/android.jar \
  -d /tmp/wg-javac crates/wineglass-android/packaging/java/io/github/sebialex1/wineglass/WineglassActivity.java
```
Result: exit 0. `javap -s` confirms the class extends `android.app.NativeActivity`
and the native descriptors match the Rust exports.

## Not yet available

- GitHub Actions run link: none yet, the workflow has not been pushed.
- APK artifact: none yet.
- Launcher screenshot: pending.
- On-device install, touch, audio: impossible here, see `BLOCKERS.md`.
