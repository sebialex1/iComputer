# android_device — launch crash diagnosis and fix

Status: done. Commit `renderer.rs` fix on `android-port`; verified on hardware.

## Task

User reported the shipped arm64 APK does not open on a Galaxy S22 (Android 16,
Xclipse 920). Diagnose and fix, with device evidence.

## Files changed

- `crates/wineglass-android/src/renderer.rs` — adapter resolution limits,
  clamped surface configuration, error instead of `caps.formats[0]` indexing.
- `docs/android-port-handoff/{STATUS,DECISIONS,EVIDENCE,BLOCKERS}.md`.
- `docs/android-port-handoff/agents/device_s22_{launcher,settings,log}.png`.

## Commands run (redacted of nothing sensitive)

```
adb devices -l                      -> R5CW10M42JP  SM_S901B  Android 16
adb logcat -d -b crash              -> RustPanic Surface::configure ... 2048
adb install -r <release apk>        -> Success
adb shell am start -W -n io.github.sebialex1.wineglass/.WineglassActivity
adb shell pidof io.github.sebialex1.wineglass   -> alive
adb exec-out screencap -p           -> device screenshots in this folder
```

## Evidence

Crash and post-fix behaviour are quoted in `../EVIDENCE.md`. Root cause and the
decision behind the fix are in `../DECISIONS.md`.

## Blockers

None remaining for startup. Guest rendering inside the APK is still unverified
because no IPA has been imported on the phone.
