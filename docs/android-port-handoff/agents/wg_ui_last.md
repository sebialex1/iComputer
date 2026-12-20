# wg_ui_last — final unwired UIKit/CoreGraphics modules

Branch: `android-port` (working tree edits only; no git commit/push/checkout/reset/stash).

## Outcome

| File | Verdict |
| --- | --- |
| `uikit_coregraphics_path_fill.rs` | WIRED |
| `uikit_coregraphics_context_state.rs` | REJECTED — no consumer for CTM/clip/line state |
| `uikit_coregraphics_gradients.rs` | REJECTED — no gradient rasteriser to dispatch into |
| `uikit_uiview_frame_bounds.rs` | REJECTED — duplicates inline `frame`/`bounds` on `ViewState` |
| `uikit_cabasicanimation.rs` | REJECTED — scene build has no frame time |
| `uikit_uiwebview_load_request.rs` | REJECTED — no UIWebView object, no content pipeline |
| `uikit_uicontentsizecategory.rs` | REJECTED — category constants are data symbols never supplied |

## Why path_fill is the only wireable one

The crate has two real C entry points into guest code: `objc_msgSend` selector
dispatch, and the `StubRegistry` symbol table that `bitmap::install` populates
with plain C names (`CGBitmapContextCreate`, `CGContextDrawImage`, …,
`crates/wineglass-frameworks/src/bitmap.rs:78-89`). So "no ObjC receiver" is not
by itself a reason to reject a CoreGraphics module — it has to clear the
stronger bar of having something on the dispatch side to act on.

`uikit_coregraphics_path_fill.rs` clears it. It shipped its own `host::install`
covering 20 symbols (`CGPathCreateMutable` … `CGContextFillPath`,
`CGContextEOFillPath`, `CGContextSetRGBFillColor`, `CGContextSetGrayFillColor`,
plus `CGContextStrokePath`/`CGContextFillRects` as ranked missing-API no-ops),
its own scanline rasteriser (`coverage`, `blend`), and its own `Paths` state
keyed by `CGContext` id. The only things missing were the three integration
points:

1. `Bitmap::surface()` accessor (`bitmap.rs:28-34`) returning
   `(ptr, width, height, stride)`. The module's `fill_context` already called
   it, but the accessor did not exist, and the fields are private to `bitmap`.
   This is an additive accessor only; no behaviour changes in `bitmap.rs`.
2. `cg_paths: uikit_coregraphics_path_fill::Paths` on `FrameworkState`
   (`lib.rs:405`). `FrameworkState` derives `Clone`, so `Paths` gained a
   `Clone` derive (`Path`, `Subpath`, `Fill`, `MissingEntry` were already
   `Clone`); no other change to the module.
3. `mod uikit_coregraphics_path_fill;` (`lib.rs:98`) and
   `uikit_coregraphics_path_fill::install(registry, state.clone())`
   (`lib.rs:1446`, immediately after `bitmap::install`).

Also fixed the module's own glue visibility, which was written for a crate-root
include rather than a `mod` declaration: `host` now imports
`crate::FrameworkState`, `wineglass_runtime::memory::GuestMemory` and
`wineglass_runtime::stubs::StubOutcome` explicitly, and `install` is
`pub(crate)` instead of `pub(super)` (the `pub(super) use host::install`
re-export failed with E0364). No test was touched or weakened.

Because the state lives in `FrameworkState` (not a process-wide static), there
is no `reset()` to add: a new `FrameworkState` starts empty, which is exactly
what `reset_session_module_state` exists to guarantee for static registries.

### Verification

```
TMPDIR=/home/mxxme/.wg-scratch/wg_ui_last /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked coregraphics_path
  test result: ok. 10 passed; 0 failed   (uikit_coregraphics_path_fill::tests::*)

TMPDIR=/home/mxxme/.wg-scratch/wg_ui_last /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked
  test result: ok. 1110 passed; 0 failed; 4 ignored
  (plus 3 integration-test binaries: 3 passed, 0 passed, 0 passed; exit 0)
```

## Rejections, with the evidence for each

### `uikit_coregraphics_context_state.rs` — no consumer

`lib.rs` answers the `CGContext` drawing symbols in two places, and neither
consults graphics state: `bitmap.rs` `draw` uses only the rect and the decoded
image, and `path_fill`'s `coverage` rasterises user-space path points directly.
Nothing applies a CTM, a clip, a line width or an alpha at paint time. Wiring
`CGContextSaveGState`/`RestoreGState`/`ConcatCTM`/`ScaleCTM`/`RotateCTM`/
`ClipToRect` would therefore register handlers whose state no drawing path ever
reads, so no guest-visible pixel or return value would change — the definition
of count theatre. Making the state real means teaching the rasteriser to apply
CTM and clipping, which is a renderer change (and belongs with whoever owns
`bitmap.rs`'s drawing semantics), not a registration.

### `uikit_coregraphics_gradients.rs` — no rasteriser to dispatch into

The module is deliberately model-only; its own log (T135) says rasterising a
gradient into guest-visible pixels was out of scope because "the port has no
CGContext rasteriser for gradients yet". That is still true: `bitmap.rs`
handles `CGBitmapContextCreate`, `CGContextClearRect`, `CGContextDrawImage`
and nothing else. Registering `CGGradientCreateWithColorComponents` /
`CGContextDrawLinearGradient` against the current bitmap path would accept the
call and paint nothing, which is worse than the unregistered stub because it
silently implies success. The missing piece is a per-pixel painter over
`Bitmap` storage — new drawing implementation, not registration.

### `uikit_uiview_frame_bounds.rs` — duplicates a wired model

`frame`, `bounds` and `setFrame:` are already answered inline from
`FrameworkState.views`' `ViewState.frame` (`lib.rs:3234`, `:3250`, `:3268`),
which is the geometry the scene builder and touch hit-testing read. The module
models `bounds`/`center`/`transform` with derived `frame`, so wiring it would
mean a second geometry model for the same selectors, with the new one dead
unless every reader in `lib.rs` switched to it — a hub-owned refactor of
`ViewState`, not a registration. Rejecting per the parallel-state rule.

### `uikit_cabasicanimation.rs` — nothing samples it

`FrameworkState::to_scene_and_actions(&self)` (`lib.rs:797`) takes no time
value, and `lib.rs` has no `CAAnimation`/`CABasicAnimation`/`addAnimation:`forKey:`
dispatch anywhere (its only "animation" hits are test strings). The module's own
`sample(t, current)` is the integration seam and its doc says driving a layer is
out of scope until the scene is built with a time parameter. Wiring class and
property hooks now would let a guest create an animation that provably cannot
move anything, so the timing model would be unobservable. Needs a frame-time
plumbing change in the scene path first.

### `uikit_uiwebview_load_request.rs` — no web view, no content pipeline

`UIWebView` exists in this crate only as a string in
`matrix_defaults.rs:84`'s common-class list; there is no object class, no
`UIWebViewDelegate` callback path and no HTML/CSS/JS engine. `WebView::load`
records a pending job and `pump` needs a transport closure the host must supply;
with no document pipeline, `pump` could at best report "fetched N bytes" and
fire `webViewDidFinishLoad:` for content that never renders and cannot be
inspected by `stringByEvaluatingJavaScriptFromString:`. Wiring would manufacture
a completion callback over a black hole, so it is rejected rather than faked.

### `uikit_uicontentsizecategory.rs` — nothing to receive

The module's own view is right that its surface is constants plus two C
functions, but the decisive point is upstream: the twelve raw values exist only
as `&str` constants inside this module. No crate provides a
`UIContentSizeCategory*` data symbol (grep over `crates/` finds the string only
in this file), so a guest cannot obtain one of those strings from the runtime,
and there is no `preferredContentSizeCategory` change source to drive
`Preferred::set`. A `UIContentSizeCategoryCompareToCategory` handler would only
ever receive null or unrecognised ids and answer `NSOrderedSame`, which is a
fabricated result. The comparing/ranking logic itself is correct and tested; it
has no dispatch-visible input yet.

## Untouched, as instructed

- `foundation_nsorderedset.rs`, `audio_sample_rate_conversion.rs` (already rejected elsewhere).
- `crates/wineglass-runtime/src/stubs/guest_tcp_readiness.rs` (owned by another agent; its working-tree modification is not mine).
- No files in other crates. `crates/wineglass-frameworks/src/gles.rs` and
  `gles/framebuffers.rs` show as modified in the shared tree but were not
  touched by this task.
