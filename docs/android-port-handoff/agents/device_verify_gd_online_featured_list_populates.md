# T452 — Verify GD online Featured list populates

## Scope
Device verification that Geometry Dash's online Featured list populates through the port.

## Status: BLOCKED — the phone went offline before the feature could be exercised
The orchestrator reported the device being disconnected and told me to treat device-area
tasks as blocked rather than wait. I confirmed it: `adb devices` now lists no devices and
`adb -s R5CW10M42JP shell echo alive` returns `device 'R5CW10M42JP' not found`. The Featured
list was never opened, so the acceptance claim (the list populates) is unproven and I am not
going to assert it.

## What I did measure while the device was still attached
- `adb devices` listed `R5CW10M42JP device`; `getprop ro.product.model` returned `SM-S901B`.
- `dumpsys package io.github.sebialex1.wineglass` reported `versionName=0.1.0`,
  `versionCode=1`, `minSdk=26`, `targetSdk=34`, `firstInstallTime=2026-12-20 20:53:41`,
  `lastUpdateTime=2026-12-20 21:49:08`.
- Launching `io.github.sebialex1.wineglass/.WineglassActivity` succeeded; the response was
  "Activity not started, intent has been delivered to currently running top-most instance",
  so the launcher was already in the foreground and drew without crashing.
- A screenshot captured at that moment shows the Library screen with one tile: the Geometry
  Dash icon labelled "Geometry", grouped under "Drop folder" — i.e. the host app sees the
  GD `.ipa` in its import drop folder. It is *not* yet imported into the library, and the
  guest was never started, so this says nothing about GD or its online feature.
- Screenshot: `/home/mxxme/.wg-scratch/t452/launcher.png` (78549 bytes). It is outside the
  repository on purpose: my Owns list for this task is this log file only, so I did not add
  a PNG under `docs/android-port-handoff/agents/`. If the orchestrator wants it in-tree,
  it needs to allow that path or copy it as the file owner.

## APK commit SHA: not obtained, and here is why
The installed build is not debuggable — `run-as io.github.sebialex1.wineglass` returns
"package not debuggable", so I could not read the app's data directory for a build-identity
file, and `/data/app/.../base.apk` is not readable without root. The launcher's build
identity is displayed on its Settings screen, which I did not capture before the device
disconnected. So this log has no SHA, which means even the device evidence above cannot be
tied to a specific commit. That is a real gap in the acceptance, not a formality.

## Blockers
- Device disconnected: no further adb work is possible, so neither the Featured list check
  nor the missing commit SHA can be obtained. Nothing about GD's online path is verified.
- GD sits in the drop folder rather than the library, so even with the phone back the flow
  needs an import first, then a launch, then navigation to the online Featured list.

## Exact next step (when a device is available again)
1. `flock /tmp/wg-phone.lock adb -s <serial> shell run-as …` is unavailable, so capture the
   build identity from the launcher's Settings screen instead, and record the SHA in this log
   before anything else — without it no device claim here is attributable.
2. Import Geometry Dash from the drop folder, launch it, and reach the online Featured list.
3. Capture `adb shell screencap` of the populated list plus
   `adb logcat -d -s wineglass*` around the request, and record both paths and the SHA here.
   If the list stays empty, record that with the logcat excerpt rather than retrying blindly.

## Sources
No web sources: this is a device-verification task, and no claim here rests on documentation.
Everything above is from `adb` output and one screenshot taken while the device was attached.
