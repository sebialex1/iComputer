# Launcher UI — blockers

Everything here is work I could not do inside the launcher file scope
(`crates/wineglass-android/src/launcher_ui.rs` and `src/launcher/`), or that the
machine cannot do at all. Each item has the evidence I actually observed and the
plan that would clear it.

## 1. No device or emulator screenshot is possible on this machine

Required proof was "a screenshot from an actual APK on ARM64 Android or an
emulator". This machine has no Android runtime:

```
$ ls /opt/android-sdk
ndk
$ ls ~/.android/avd
ls: cannot access '/home/mxxme/.android/avd': No such file or directory
$ which gradle apksigner aapt2
(no output)
$ adb devices
List of devices attached
(empty)
$ ls crates/wineglass-android/packaging
AndroidManifest.xml  java  res
```

So there is no system image, no AVD, no `adb` target, no APK packaging toolchain
and no `aapt2`/`apksigner`. The crate only produces
`target/aarch64-linux-android/debug/libwineglass_android.so`; turning that into
an installable APK needs the packaging project plus a build-tools install, which
is outside my file scope and not present here.

Consequence: every screenshot in this folder is produced by compiling the real
`launcher_ui.rs` into a desktop offscreen egui harness and painting it with
wgpu at 1170x2532, ppp 3.0 (see `EVIDENCE.md`). They are labelled `preview_*`
for that reason. They are faithful to layout and rendering because they run the
same widget code, but they are not device evidence, and the About row inside
them reports the harness host (`x86_64-linux` was removed from About for this
reason; what remains is version, commit and `390 x 844 dp @ 3.00x`).

Plan to clear: install a system image and an emulator, build the APK from
`crates/wineglass-android/packaging`, install over `adb`, and capture with
`adb exec-out screencap`. That is a packaging/CI task, not a launcher UI task.

## 2. Commit SHA cannot be embedded from inside my file scope

Required "embed commit SHA in About at build time, remove 'not embedded'". The
crate has no build script and no environment plumbing for it:

```
$ ls crates/wineglass-android/build.rs
ls: cannot access 'crates/wineglass-android/build.rs': No such file or directory
$ rg -n "option_env!\(\"GIT" crates --glob '*.rs'
(no matches)
```

`option_env!("WINEGLASS_COMMIT")` is wired in `launcher_ui.rs`: the moment a
build script or CI exports it, About shows the real SHA with no UI change. I
cannot add a `build.rs` (not in my file scope) and I will not hardcode today's
`cccfad4`, because it goes stale on the next commit and would be a false claim.

Plan to clear: add
`println!("cargo:rustc-env=WINEGLASS_COMMIT={}", git rev-parse --short HEAD)`
to a crate `build.rs`, or export it in CI. About then displays it automatically.

## 3. Runtime settings were omitted, not faked

These were requested as settings that "must affect runtime". Every one of them
lives in `renderer.rs`, `guest.rs`, `platform.rs` or `intent.rs`, which I am not
allowed to touch, and there is no `Action` variant that could carry them:

- Display scale / fit / rotation / status bar — the guest surface geometry is
  owned by `renderer.rs`/`platform.rs`. No pref reaches them.
- Audio toggle / volume — `wineglass-host` audio (`audio_aaudio.rs`) is outside
  the Android launcher crate and has no launcher-facing control surface.
- Input touch / keyboard overlay — input translation is `platform.rs`.
- Performance frame cap / debug overlay — frame pacing is the host loop.
- Compatibility missing-API logging / auto-stub — the interpreter and its
  logging live in `wineglass-frameworks`/host.
- Storage clear cache / data with sizes — per-app guest data is created and
  owned by the host; the launcher has no API to measure or delete it.
- Add / remove source folders — `intent.rs` exposes only `pick_ipa`; there is no
  folder (tree) picker, so a real "Add folder" cannot be built. The row was
  removed rather than shipped dead. `Folders` now lists the two real roots with
  short display names (`apps`, `import`-style, last two path components), a real
  `Import from drop folder` action and a real `Rescan on resume` toggle.

Sections that shipped instead are the ones that genuinely act on launcher state
and persist to `launcher.json`: `Appearance` (icon size 48/56/64/72 dp, grid 4/5
columns, both applied on the next frame), `Folders`, `Hidden apps`, `Logs`,
`About`.

Plan to clear each runtime control: define the pref shape in `launcher/prefs.rs`
(done pattern), then add one `Action` variant per control (for example
`Action::SetGuestScale(f32)`) and honour it in `platform.rs`. That needs edits
outside my scope and a wiring contract from the host owner.

## 4. Desktop-only features deliberately not ported

- Search field: no keyboard on the target, so the desktop `TextEdit` search is
  gone. Tapping is the only input.
- Hover states and right-click context menus: touch only; a 450 ms long-press
  opens the app sheet instead.
- `rfd::FileDialog` import and "open file location" (`explorer.exe`/`xdg-open`):
  replaced by `intent::pick_ipa` through `Action::ImportIpa`; there is no shell
  on Android.
- Screen-capture hooks from the desktop launcher (`capture_screen`,
  `capture_menu`) are desktop debugging aids and have no Android equivalent.

## 5. Honest stubs that remain

- `Clear data` in the app sheet writes a `wlog!` line and shows a notice; per-app
  guest data deletion needs a host API (item 3).
- `Copy` / `Share` for the log return `Action::CopyText` / `Action::ShareText`
  for the host to perform. The offscreen harness proves the action is emitted
  with the right payload, not that Android's clipboard and share sheet open.
