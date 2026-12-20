# audio_cpu (#14)

## Scope
Per-pump CPU cost of guest audio (prepare/finish render, nonzero scan, ring push/pull), underrun fill, ring sizing, logging rate. Note: the bridge lives at crates/wineglass-frameworks/src/audio_bridge.rs (not wineglass-host); crates/wineglass-android/src/audio.rs is a 16-line stub (no change needed).

## Files changed
- crates/wineglass-frameworks/src/audio_unit.rs: read_pcm single-pass F32/I16 decode (no iterator-adapter chain, one finite check); new tests `underrun_after_partial_render_is_silence_filled_and_counted` and ignored `pump_cost_bench`.
- crates/wineglass-frameworks/src/audio_bridge.rs: `count_nonzero_frames` plain loop replaces filter/any iterator chain in `finish`.

## Commands
/tmp/wg-build.sh test -p wineglass-frameworks --offline --locked audio_
/tmp/wg-build.sh test -p wineglass-frameworks --offline --locked pump_cost_bench -- --ignored --nocapture

## Test output
test audio_unit::tests::underrun_after_partial_render_is_silence_filled_and_counted ... ok
test result: ok. 38 passed; 0 failed; 1 ignored

## Measured evidence (desktop x86_64, dev/test profile = opt-level 0 for frameworks; absolute numbers pessimistic vs release; 256-frame stereo f32 block)
Before (1 run): prepare 601 ns, finish 70287 ns, push 31224, pull 29424, total 131537 ns/pump
After (3 runs): finish 25593 / 25789 / 27830 ns; total 84750 / 86317 / 90376 ns/pump
=> finish_render ~2.6x faster at opt0, total ~35% less. Only one before-run succeeded because the shared tree was mid-edit by other agents; treat as indicative. Not measured on device.
Android refill: up to 32 callbacks/tick x 256 frames; at ~85us (opt0) that is ~2.7 ms worst-case host-side overhead, excluding guest callback time. Release/device numbers not measured.

## Findings (no change made)
- Ring (audio_output.rs, owned by audio_latency) is lock-free atomics; underrun fill is already zero-fill with counter (test added at the bridge-adjacent level). Push/pull cost (~30 us each at opt0) is dominated by per-sample atomic stores/loads and a redundant is_finite scan in try_push; belongs to audio_latency/audio_output.rs.
- Bridge mutex is held across finish (copy+push) but not across the guest callback; no contention on audio thread (AAudio callback only touches the ring).
- Logging already rate limited: trace budget 64 lines total; android refill logs only on failure and then stops pumping.
- Ring size 8192 frames Android (about 170 ms at 48k), 1024 desktop: left unchanged, no device data to justify.
- MP3 decode (audio_mp3.rs / audio_file_mp3.rs) not benchmarked; out of time budget.

## Blockers
Device test requires CI APK. Shared tree intermittently fails to compile from other agents' edits.

## Requested integration
Optional: in Cargo.toml add `[profile.dev.package.wineglass-host] opt-level = 2` and same for wineglass-frameworks audio benches for realistic numbers.

## Exact next step
Orchestrator: have audio_latency drop the double finite scan / use bulk copies in try_push/read_into; benchmark MP3 decode separately; measure pump time on device after CI APK.
