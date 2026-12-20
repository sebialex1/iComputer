# guest_runtime stream handoff

Branch `android-port`, working tree only — nothing committed.

Owns: `crates/wineglass-android/src/guest.rs`, `crates/wineglass-android/src/audio.rs`,
`crates/wineglass-host/src/audio_aaudio.rs`, audio-bridge routing.

## What was built

The guest (iOS app) now runs in-process in the Wineglass interpreter on Android,
following the CLI reference sequence in `crates/wineglass-cli/src/main.rs`
rather than a new design. Frames are published to the host through the existing
`EmbeddedShell`/`FrameMailbox` path, touches go back through a
`SurfacePointerSink`, and guest audio can optionally reach AAudio.

### Files changed

| File | Change |
| --- | --- |
| `crates/wineglass-android/src/guest.rs` | Rewritten (762 lines). Real `GuestSession::start` implementing the CLI guest run sequence, a live worker thread for frames/touch, and a port of `bundle.rs` validation (`load_bundle`, `inspect_resources`, container setup under `data.paths.files/containers/app-<id>`). Public API unchanged: `GuestStart`, `GuestSession::{start,pointer_sink,poll,shutdown}`, `GuestExit::{Closed,Failed}`. |
| `crates/wineglass-android/src/audio.rs` | New. `host_output_available()` — the guest-audio opt-in (`WINEGLASS_ENABLE_AUDIO`), mirroring the CLI. |
| `crates/wineglass-android/src/lib.rs` | One added line, `mod audio;`. Needed for the module above; not in the do-not-edit list. |
| `crates/wineglass-host/src/audio_aaudio.rs` | New (205 lines). AAudio sink: builds a shared-mode Float32 output at the guest ring's rate/channels, pulls PCM in the real-time data callback via `PcmConsumer::read_into` (zero-fill on underrun), exposes `start`/`is_running`/`stop`/`Drop`. Linked directly with `#[link(name = "aaudio")]`. |
| `crates/wineglass-host/src/lib.rs` | `#[cfg(target_os = "android")] pub mod audio_aaudio;`. |
| `crates/wineglass-frameworks/src/audio_bridge.rs` | The task named `crates/wineglass-host/src/audio_bridge.rs`, which does not exist; the `Sink` trait, `AudioBridge::with_provider` and `open_platform` live here. Added: an Android `impl Sink for AaudioOutput`, an Android arm in `open_platform` that opens the AAudio sink and maps failure to `NO_CONNECTION` with a log line, and widened the `AudioBridge::new` gate to `enabled && (windows || android)`. Windows and Linux behaviour is unchanged: the fallback arm is now `#[cfg(not(any(windows, target_os = "android")))]` and still returns the same "unimplemented" error there. |

Nothing under `.github/`, `scripts/`, `packaging/`, `platform.rs`, `launcher_ui.rs`,
`renderer.rs`, `appdata.rs`, `logfile.rs`, `intent.rs` or `wineglass-graphics` was touched.

## Commands run and results

All from `crates/wineglass-android`:

```
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 \
  cargo ndk -t arm64-v8a -P 26 check --locked
```

- Passed repeatedly up to 16:30 (green, warm 1–6 s) with the current guest code
  and the current link-based `audio_aaudio.rs`. After 16:31 it sometimes reports
  green from a stale fingerprint while a full build fails; see Blockers.

```
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 \
  cargo ndk -t arm64-v8a -P 26 build --locked
```

- Succeeded at 16:30 (`Finished dev profile ... in 15.68s`), producing
  `crates/wineglass-android/target/aarch64-linux-android/debug/libwineglass_android.so`
  (146,108,320 bytes).

```
ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 \
  cargo ndk -t arm64-v8a -P 26 build --release --locked
```

- Fails on code in another stream's files (exact text under Blockers), so this
  stream has no release `.so` to show. Root took over the release build after
  fixing those files; release verification therefore belongs to root, not here.
  What this stream did verify in release profile is `wineglass-host` itself,
  which is where the AAudio module lives:

```
CARGO_BUILD_JOBS=2 cargo check -p wineglass-host --target aarch64-linux-android \
  --release --locked
  Finished `release` profile [optimized] target(s) in 28.42s
```

Link evidence for AAudio in the built debug `.so`:

```
llvm-readelf -d libwineglass_android.so | grep NEEDED
  ... Shared library: [libaaudio.so] ...
llvm-nm -D libwineglass_android.so | grep AAudio
  U AAudioStreamBuilder_openStream
  U AAudioStream_close
  U AAudioStream_requestStart
  ... (all called entry points present as undefined, resolved by the loader)
```

Before the API-26 switch the same code failed to link with
`ld.lld: error: unable to find library -laaudio`. With `-P 26` it links and the
`symlink` to `libaaudio.so` is recorded in `DT_NEEDED`.

## How far the guest startup path gets

`GuestSession::start` runs this sequence synchronously on the calling thread,
matching the CLI's threading model:

1. Locate and validate the `.app` bundle (`load_bundle`): Info.plist, executable
   name, resource inventory, container subdirectories (`Documents`, `Library`,
   `Library/Preferences`, `tmp`) under `files/containers/app-<bundle-id>`.
2. Parse the Mach-O image (`wineglass_macho::parse`), log segments/imports/linked
   libraries.
3. Build `FrameworkState` (landscape, default display profile, density 1,
   container, offline = false), install stubs (`StubRegistry::with_builtins` +
   `install_framework_stubs`), set up `AudioBridge::new(audio::host_output_available())`
   and `install_guest_audio`.
4. `build_plan`, load the image, index `__objc_classlist`, run class initializers
   and the entry point with the CLI's step budget
   (`MAX_INTERACTIVE_STARTUP_STEPS` / `RAW_BINARY_STARTUP_STEPS`).
5. Check launch blockers (`app_launched` with no key window) and, for apps that
   ask for it, dispatch `applicationDidBecomeActive`.
6. Warm-up display ticks, then capture the first scene
   (`prepare_scene_layout` + `to_scene_and_actions`), extract draws from the
   surface node, and only then attach a `FrameMailbox`.
7. Spawn the `wineglass-guest` worker running the live loop: display callbacks at
   the CLI's step ceilings, publish a frame when the draw list `Arc` changes,
   apply touches from the channel (`guest_touch_time` timestamps), honour
   `Shutdown`.
8. Return `(GuestSession, ShellConfig)` with `ShellMode::GuestScene`.

Failure at any step returns `Err(String)` with the real cause, and
`platform.rs`'s existing `wlog!` path puts it in the in-app log viewer. Key log
lines: `guest start failed:`, `guest startup:`, `guest image:`,
`guest audio enabled:`, `guest startup budget:`, `guest entry returned code=`,
`guest execution blocked:`, `guest UI ready:`, `guest received {phase:?}`,
`guest worker stopped:`, `guest shutdown requested:`, plus `[bundle]` resource
lines.

## Verified vs unverified

Verified:

- Compiles for `aarch64-linux-android` (debug `check` and `build`, `-P 26`), and
  `wineglass-host` — the crate holding the AAudio module — also type-checks in
  release profile for the same target.
- Links, with `libaaudio.so` in `DT_NEEDED` and every AAudio symbol this code
  calls resolved at link time.
- The guest sequence mirrors the CLI step for step, including the step budgets,
  scene capture and the "no mailbox until draws exist" rule.

Unverified — no runtime evidence exists for any of this:

- No iOS app has ever been started by this code. There is no Android device
  (`adb devices` is empty) and no emulator in `/opt/android-sdk` (NDK only), so
  nothing here has executed. Do not read "builds" as "runs".
- Frame publication, touch delivery, scene layout and shutdown timing are
  untested at runtime.
- AAudio has never opened a stream. See below.

## AAudio: does it open a stream?

Yes, in code: when the sink is constructed it calls
`AAudio_createStreamBuilder`, sets direction/sharing/format/channels/sample rate
and a data callback, then `AAudioStreamBuilder_openStream` and
`AAudioStream_requestStart`, and reports AAudio's own result text on failure.

No, in practice here: it could not be exercised at all. There is no device and no
emulator, so nothing has run. Whether a real stream opens, what latency or
underrun behaviour looks like, and whether the callback copy is fast enough are
all unknown. The only AAudio evidence is link-time symbol resolution.

It is also gated: `host_output_available()` is true only when
`WINEGLASS_ENABLE_AUDIO` is set in the environment, exactly like the CLI. With it
unset — the default — `AudioBridge::new(false)` leaves guest audio disabled, so
an app that asks for audio gets AudioToolbox's honest "no output" answer. No stub
pretends to play: nothing is silently discarded. When the sink fails to open, the
bridge logs `[AudioToolbox] AAudio output open failed: <AAudio text>` and reports
`NO_CONNECTION`; a failed `stop` logs `[AudioToolbox] AAudio output stop failed:`.

Caveat for whoever tests this: `std::env::var_os` on Android reads the process
environment, which normally does not contain app-set config. Setting the flag may
need `adb shell setprop`-style plumbing or a launcher toggle in a later change.
Today the practical effect is "audio off", which is honest, not broken.

## Deliberate deviations from the CLI

1. `applicationDidBecomeActive` is dispatched at worker start when the app has an
   activation window, because on Android the surface is already presented by the
   time the guest starts; the CLI fires it from a native focus event that
   `platform.rs` does not expose.
2. A guest display-callback interpreter fault ends the worker with
   `GuestExit::Failed(reason)` and the launcher regains control. The CLI instead
   leaves the window up with ticking disabled. This is a product choice for
   Android; say so if it is wrong.
3. `on_action` is a no-op and `on_text` is `None`: with a `SurfacePointerSink` set,
   `shell.rs` routes taps straight to the guest via `prepare_touch`, so launcher
   actions are not in play while a guest runs.

Known risk: startup is synchronous on the calling (UI) thread, as in the CLI.
Large apps could exceed ANR limits. If that shows up on a device, the fix is to
move `launch()` onto the worker and have `start` return before the first scene —
a change in `platform.rs` contract, so it needs coordination.

## Blockers

1. Release build was blocked by a concurrent edit outside this stream; root fixed
   `platform.rs` at 16:37 and runs the release build. Kept here because the
   failure mode is worth knowing. Exact text:

```
error[E0004]: non-exhaustive patterns: `Action::ImportIpa`, `Action::CopyText(_)` and `Action::ShareText(_)` not covered
   --> src/platform.rs:354:19
    |
354 |             match action {
    |                   ^^^^^^ patterns `Action::ImportIpa`, `Action::CopyText(_)` and `Action::ShareText(_)` not covered
note: `Action` defined here
   --> src/launcher_ui.rs:55:10
error: could not compile `wineglass-android` (lib) due to 1 previous error
```

`launcher_ui.rs` gained three `Action` variants; `platform.rs`'s match arm has not
caught up. Both files belong to other streams, so this stream did not touch them.
Note that `cargo ndk ... check` can report green from a stale fingerprint while a
full build fails; trust `build` when in doubt.

2. Artifact path in the task brief is wrong. The crate is excluded from the
workspace (`exclude = ["crates/wineglass-android"]` in the root `Cargo.toml`), so
the `.so` lands at
`crates/wineglass-android/target/aarch64-linux-android/debug/libwineglass_android.so`,
not `<repo>/target/...`.

3. `crates/wineglass-host/src/audio_bridge.rs` does not exist; the routing was
edited in `crates/wineglass-frameworks/src/audio_bridge.rs` as described above.

## Next steps

1. Root owns the release build now (the blocking `platform.rs` edit is fixed).
2. On a device: launch a simple UIKit app, confirm `guest UI ready:` in the log
   viewer, confirm frames animate and taps reach the guest.
3. Only then attempt audio: set `WINEGLASS_ENABLE_AUDIO`, confirm
   `guest audio enabled: true` and that no `AAudio output open failed` line
   appears.
