# vulkan_pacing (#9)
## Scope
Audit of Vulkan present pacing in wineglass-graphics (shell.rs host loop, frame_profile.rs). resident_present.rs not modified.
## Findings (code audit)
- Present mode: window_preferences.present_mode returns Fifo unless vsync is off and Immediate is available. Mailbox is deliberately never used.
- desired_maximum_frame_latency = 2 (shell.rs surface config). Not changed: no on-device evidence that 1 helps, and it risks throughput.
- CPU blocks in get_current_texture (FIFO back-pressure). This was previously only visible with WINEGLASS_HOST_FRAME_TRACE, and only on slow frames.
- Guest cadence vs display tick: existing profiler counted guest publication gaps and host submission gaps, but not acquire blocking.
## Files changed
- crates/wineglass-graphics/src/frame_profile.rs: HostProfiler adds acquire and present_call Samples (n, p95, worst) in the existing 1 s WINEGLASS_FRAME_STUTTER_TRACE=1 line; test extended.
- crates/wineglass-graphics/src/shell.rs: records acquire time and submit+present time; logs present_mode, max_frame_latency and available modes once at surface configure.
## Commands run
/tmp/wg-build.sh test -p wineglass-graphics --offline --locked frame_profile
## Test output
3 passed; 0 failed (frame_profile tests, including acquire/present_call assertions)
## Measured evidence
None on device or desktop; this is instrumentation only. Compile-checked/desktop unit-tested only. No before/after numbers, so no tuning changes made.
## Blockers
New code needs a CI APK before it can be measured on the phone.
## Requested integration
None.
## Exact next step
On a CI APK, run with WINEGLASS_FRAME_STUTTER_TRACE=1 and read acquire=[...] and present_call=[...]. If acquire p95 is close to one display period while guest gap is steady, try max_frame_latency=1 and compare gap p95/worst and publication_age.
