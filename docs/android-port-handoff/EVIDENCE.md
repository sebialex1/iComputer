# Evidence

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
