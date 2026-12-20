# wg_gl_last — last unwired GLES modules

## Scope

Four pure helper modules remained without a call site under
`crates/wineglass-frameworks/src/gles/`: `glreadpixels_depth`, `glpolygonoffset`,
`gldrawarrays_instancing`, `framebuffer_completeness`. This task owned
`crates/wineglass-frameworks/src/gles.rs` and `crates/wineglass-frameworks/src/gles/*.rs`
for registration and call sites only. `lib.rs` and other crates were not touched.

Branch: `android-port` only.

## Verdicts

| file | verdict | call path |
|---|---|---|
| `glpolygonoffset.rs` | WIRED | `glPolygonOffset` registration + `glEnable`/`glDisable(GL_POLYGON_OFFSET_FILL)` + `glGetFloatv(GL_POLYGON_OFFSET_FACTOR/UNITS)` |
| `framebuffer_completeness.rs` | WIRED | `Framebuffer::status` (used by `glCheckFramebufferStatus` dispatch) delegates to `framebuffer_completeness::status` |
| `glreadpixels_depth.rs` | REJECTED | no `glReadPixels` entry point exists and no per-pixel depth samples are stored |
| `gldrawarrays_instancing.rs` | REJECTED | no instanced entry point and no vertex-attribute divisor state; its checks duplicate existing draw bounds |

## Changes

### `crates/wineglass-frameworks/src/gles.rs`

- Added `mod glpolygonoffset;`.
- Added `Context.polygon_offset: glpolygonoffset::PolygonOffset` (Default keeps factor and
  units at zero and the fill enable off).
- `glEnable` / `glDisable`: for `GL_POLYGON_OFFSET_FILL` (0x8037) also set
  `set_fill_enabled(true/false)` alongside the existing capability set, so `glIsEnabled`
  and the stored offset state agree.
- `glGetFloatv`: `GL_POLYGON_OFFSET_FACTOR` (0x8038) and `GL_POLYGON_OFFSET_UNITS` (0x2A00)
  return `PolygonOffset::query`, initial 0 as the specification requires, instead of
  `GL_INVALID_ENUM`.
- Added a dedicated `glPolygonOffset` registration (two float arguments arrive in `fp[0]`
  and `fp[1]`), storing factor and units for the current EAGLContext.
- Added `polygon_offset_state_is_set_and_queryable_through_gl_entry_points`, which dispatches
  `glPolygonOffset`, reads both values back through `glGetFloatv`, and checks the enable
  toggles without discarding the stored values.

### `crates/wineglass-frameworks/src/gles/framebuffers.rs`

- Added `#[path = "framebuffer_completeness.rs"] mod framebuffer_completeness;`.
- Replaced `Framebuffer::status`'s inline rules with a translation of the three attachment
  points into `framebuffer_completeness::{Attachments, Format, Image, Slot, Source}` and a
  call to `framebuffer_completeness::status(...).constant()`. Every use of
  `glCheckFramebufferStatus` now goes through the single decision point.
- Deliberate semantic change already documented in the module: a depth or stencil attachment
  next to a renderable colour attachment now reports `FRAMEBUFFER_COMPLETE` instead of
  `FRAMEBUFFER_UNSUPPORTED`, matching the default framebuffer treatment. Existing
  `framebuffers` tests still pass unchanged.

## Rejections

1. `glreadpixels_depth.rs` — the crate registers no `glReadPixels` handler anywhere; the only
   mention is a runtime performance probe for `_glReadPixels`
   (`crates/wineglass-runtime/src/cpu/performance.rs:254`). The renderer keeps depth *state*
   only and never writes per-pixel depth, so nothing can supply
   `DepthBuffer.samples`; the module explicitly refuses to fabricate samples. Wiring would
   mean inventing a depth storage and readback path, not attaching this module to an
   existing entry point.
2. `gldrawarrays_instancing.rs` — `glDrawArraysInstanced` is not registered, no vertex
   attribute carries a divisor, and `glDrawArrays`/`glDrawElements` have no instanced
   variant to hook. Its `validate` and frame-budget checks also duplicate the bounds already
   enforced in `gles/draw.rs`. There is no honest call site to add.

## Commands and results

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_gl_last /tmp/wg-build.sh test \
  -p wineglass-frameworks --offline --locked gles
```

```
test gles::polygon_offset_state_is_set_and_queryable_through_gl_entry_points ... ok
test result: ok. 143 passed; 0 failed; 2 ignored; 0 measured; 969 filtered out
```

This includes all 16 `framebuffer_completeness` tests (differential included) and all
`glpolygonoffset` tests.

Full gate:

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_gl_last /tmp/wg-build.sh test \
  -p wineglass-frameworks --offline --locked
```

```
test result: ok. 1110 passed; 0 failed; 4 ignored; 0 measured; 0 filtered out
```

During the first attempt the crate briefly failed to compile in
`uikit_coregraphics_path_fill.rs` (E0364/E0432/E0603), a file owned by another concurrent
stream and outside this task's scope. It was fixed by its owner minutes later; no change was
made here. The green results above are from the tree with that fix in place.

## Notes

- `framebuffers.rs` now has unused `INCOMPLETE_ATTACHMENT`, `MISSING_ATTACHMENT`,
  `INCOMPLETE_DIMENSIONS`, `UNSUPPORTED` constants and `Attachment::size_for_slot`; they are
  warning-only dead code and were left in place rather than deleting code other streams may
  still reference. `COMPLETE` is still used.
- No git commit, push, checkout, reset or stash was run.
