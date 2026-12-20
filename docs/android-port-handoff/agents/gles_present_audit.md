# gles_present_audit (#10)

## Scope
Audit of crates/wineglass-frameworks/src/gles.rs and gles/** (present, readback, texture upload, state caching).

## Findings
- Present (`Context::present`): no pixel copy. It moves the draw list (`mem::take`) into an `Arc<Vec<..>>` SceneNode. The GLES layer records draws and does not own a Vulkan swapchain; the actual GPU present lives in wineglass_graphics (out of scope for my files). `observe_window_renderbuffer_present` is metadata only.
- Texture upload: Rgba8 with tightly packed rows already reuses the single guest read Vec (no per-row copy). Other formats convert row by row (one read Vec per row plus a push); a bulk read for the strided case is possible but unmeasured, so left alone.
- Texture fetch (`Framebuffers::texture`) returns an `Arc` clone and flushes pending GPU work only when the pixels are actually needed; `texture_dimensions` avoids the flush. Good.
- Unnecessary stall fixed: `[gles] texture N uploaded WxH` was written to stderr (logcat on Android) on every glTexImage2D. Now gated behind the existing WINEGLASS_UI_TEXTURE_TRACE env, cached in a OnceLock.
- present_log is already quiet by default.
- No readback copy (glReadPixels) path was found in the gles files I checked; framebuffer readback happens via `gpu_pending::flush` only on demand. I did not audit framebuffers_gpu_pending.rs internals in depth.

## Files changed
crates/wineglass-frameworks/src/gles.rs (gated log, helper), gles/texture_upload_tests.rs (test).

## Commands run
/tmp/wg-build.sh test -p wineglass-frameworks --offline --locked texture_upload

## Test output
`test result: ok. 4 passed; 0 failed; 1 ignored` (texture_upload filter, desktop).

## Measured evidence
None. No timing was measured; the log removal is a reasoning-based reduction of one stderr write per upload. Desktop-tested only, not device-tested.

## Blockers
None.

## Requested integration
None.

## Exact next step
Measure upload cost with and without trace on device after the next CI APK; consider bulk-read for padded-stride and non-Rgba8 uploads.
