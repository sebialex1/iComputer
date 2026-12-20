# audio_latency (#13)

## Scope
AAudio output latency/robustness in wineglass-host audio_aaudio.rs and audio_output.rs.
EVIDENCE.md has no prior underrun numbers (AAudio is listed there only as device-unverified).

## Files changed
- crates/wineglass-host/src/audio_output.rs: new pure `sizing` module (capacity clamp, initial buffer = 2 bursts, BufferTuner grows one burst per new xrun up to capacity and never shrinks, timestamp-based output latency) plus 4 unit tests.
- crates/wineglass-host/src/audio_aaudio.rs: rewritten around Arc<Inner>.
  - PERFORMANCE_MODE_LOW_LATENCY, with retry in default mode if the open fails. Sharing stays SHARED.
  - Callback size no longer forced to buffer/2, so it follows the device burst.
  - Starts at 2 bursts and tunes with setBufferSizeInFrames from getXRunCount every 4 callbacks. The `buffer_frames` argument is now the maximum, not a fixed size.
  - Error callback: on ERROR_DISCONNECTED a thread reopens the stream (up to 5 attempts, backoff), reusing the same ring and consumer. Other errors set running=false.
  - New accessors: latency_ms() (getTimestamp + getFramesWritten), xrun_count(), buffer_size_frames(), restart_count().
  - One eprintln on open with mode, burst, buffer and capacity.

## Commands run / test output
- Sizing module extracted and run standalone with rustc --test: `4 passed; 0 failed`.
- `/tmp/wg-build.sh test -p wineglass-host sizing` fails to compile for a reason outside my files: sandbox::Kind lacks Ord (an E0277 sort error, another agent's file).
- Android check: workspace check fails in wineglass-runtime (missing module `dispatch`, another agent's work). The host-only check failed because /tmp is a full tmpfs (0 bytes free). So audio_aaudio.rs is NOT compile-verified.

## Measured evidence
None on device. Before/after underrun and latency numbers need a CI APK. After install, run `adb logcat -d -s RustStdoutStderr | grep AAudio` for the open line, and use xrun_count/latency_ms.

## Blockers
- /tmp is full (3.9G tmpfs), so NDK builds fail.
- Other agents' in-progress files break the host test build and the runtime check.

## Requested integration
Optional: audio_bridge.rs (audio_cpu, #14) can log `latency_ms()`, `xrun_count()` and `buffer_size_frames()` periodically. `Sink::running()` now goes false briefly during a restart and returns true again.

## Exact next step
Free /tmp and re-run `ndk ... check --locked -p wineglass-host` from the repo root. Fix any compile errors in audio_aaudio.rs, then measure on the device with a CI APK.
