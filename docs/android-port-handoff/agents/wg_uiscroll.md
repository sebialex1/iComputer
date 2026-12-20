# wg_uiscroll — UIScrollView offset/contentSize/zoom + scrollViewDidScroll: delivery

## Scope
Wire the three UIScrollView modules to real runtime state and a real guest callback path:
`alloc`/`init` creates a `ViewState`, `setContentOffset:` / `setContentSize:` / `setContentInset:` /
`setZoomScale:` (and the zoom limits) store real state, and an offset change delivers exactly one
`scrollViewDidScroll:` to a delegate that implements it. `lib.rs` is not edited by me: the exact
integration patch is below.

## Files changed
- `crates/wineglass-frameworks/src/uikit_uiscrollview_contentoffset.rs`
  - Runtime wiring: `register_class` (`UIScrollView`, superclass `UIView`), `instance_message`
    (`init`, `initWithFrame:`, `setContentOffset:`, `setContentOffset:animated:`, `contentOffset`,
    `setContentSize:`, `contentSize`, `setContentInset:`, `contentInset`, `delegate`, `setDelegate:`),
    `reset`, and a `content_size` accessor for the zoom surface.
  - Per-object state is `ScrollOffset` plus the delegate object id, in a `thread_local`
    `HashMap<u64, RuntimeScroll>` — the interpreter runs guest code on one thread, and a per-thread
    registry keeps unit tests isolated. No `FrameworkState` field was needed, so no shared-struct edit.
  - The model's `bounds_size` is mirrored from the live `ViewState.frame` on each offset message, so
    the scrollable range is computed against real layout.
  - 6 new tests (see below).
- `crates/wineglass-frameworks/src/uikit_uiscrollview_delegate_callbacks.rs`
  - `did_scroll(g, scroll_view, delegate) -> Option<StubOutcome>`: resolves the delegate's class, looks
    up its real guest IMP for `scrollViewDidScroll:`, interns the selector, and returns
    `StubOutcome::CallGuestWithArgs(imp, [delegate, selector, scroll_view, 0…])`. `None` for a nil
    delegate or one that does not implement the optional method (UIKit never sends those).
  - 1 new test; 3 pre-existing tests' expectations corrected (see "Test output").
- `crates/wineglass-frameworks/src/uikit_uiscrollview_zoom.rs`
  - Runtime wiring: `instance_message` (`zoomScale`, `setZoomScale:`, `setZoomScale:animated:`,
    `minimumZoomScale`, `setMinimumZoomScale:`, `maximumZoomScale`, `setMaximumZoomScale:`), `reset`,
    `SELECTORS`, and `Zoom::set_bounds_size` / `Zoom::set_content_size` so the model's geometry follows
    the live view frame and the offset surface's content size.
  - Per-object `Zoom` state in a `thread_local` registry, same reasoning as the offset surface.
  - 2 new tests.
- `docs/android-port-handoff/agents/wg_uiscroll.md` (this log) and one row appended to
  `docs/android-port-handoff/WIRED_LEDGER.md`.

No other file was touched. No git operation was run.

## Real call path (what a guest does)
1. Guest calls `objc_msgSend([UIScrollView alloc], "init")` or `initWithFrame:` → `instance_message`
   answers, `ensure_view` creates the `ViewState` (`ViewKind::View`, since `UIScrollView` is a
   `UIView` subclass), so the view is on the render/layout path.
2. Guest sets `contentSize`, `contentInset`, `delegate`.
3. Guest calls `setContentOffset:` → the target `CGPoint` arrives in `d0/d1` (`a.fp[0..2]`), the
   `ScrollOffset` is updated, and — only when something actually moved — `did_scroll` returns the
   delegate's `CallGuestWithArgs`, so the guest's real ARM64 `scrollViewDidScroll:` IMP runs before
   `setContentOffset:` returns. A no-op assignment delivers nothing, matching the model's documented
   "one direct change is one callback".
4. `setZoomScale:` clamps into `minimumZoomScale … maximumZoomScale` and stores the clamped value;
   `zoomScale` reads it back.

## Commands run
```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_uiscroll \
  /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked scrollview -- --nocapture
```
This run needed the module declarations to exist, so I temporarily applied the `lib.rs` patch below,
ran the test once, then removed exactly my own four hunks again (verified: `rg uiscrollview lib.rs`
finds nothing, and the concurrent hub edits from other agents were left untouched).

## Test output (excerpt, that run)
```
test uikit_uiscrollview_delegate_callbacks::tests::did_scroll_calls_the_delegates_real_imp_with_the_scroll_view_as_sender ... ok
test uikit_uiscrollview_zoom::tests::zoom_scale_stores_real_state_and_stays_inside_the_limits ... ok
test uikit_uiscrollview_zoom::tests::animated_zoom_lands_on_the_same_scale_as_the_direct_setter ... ok
test uikit_uiscrollview_delegate_callbacks::tests::scroll_to_top_respects_the_documented_gates ... FAILED
test uikit_uiscrollview_delegate_callbacks::tests::zoom_scale_is_clamped_into_the_configured_limits ... FAILED
test uikit_uiscrollview_delegate_callbacks::tests::photo_viewer_scenario_produces_the_documented_callback_trace ... FAILED

test result: FAILED. 37 passed; 3 failed; 0 ignored; 980 filtered out
```
The three failures were pre-existing tests in my own file (never compiled before, since the module was
not declared), not the new wiring, and each failed on a wrong expectation rather than a model bug:
1. `scroll_to_top_respects_the_documented_gates` expected `["DidScroll","DidScrollToTop"]` from a
   `Responds::none()` delegate, but optional methods are only sent to a delegate that responds to them,
   so the correct observation is no callback while the scroll still happens. Now asserts empty calls plus
   `content_offset() == top_offset()`.
2. `zoom_scale_is_clamped_into_the_configured_limits` asserted `zoom_to(5.0)` was empty while the scale
   was 1.0 with a maximum of 3.0; clamping to 3.0 *is* a change, so `scrollViewDidZoom:` must be
   delivered. Now asserts `["DidZoom"]` and scale 3.0.
3. `photo_viewer_scenario_produces_the_documented_callback_trace` expected `content_offset() == (0,0)`
   after a status-bar tap from `(-260,-80)`, but scroll-to-top lands on `top_offset()`, which keeps the
   pan's horizontal offset. Now asserts `content_offset() == top_offset() == (-260, 0)`.
These three fixes are reasoned from the module's own documented rules but were made after the cargo
freeze, so they are **compile-unverified** — the orchestrator's verification gate is the first run that
compiles them.

## Post-freeze static changes (compile-unverified)
After the cargo freeze I made two edits by static reasoning only, both in my own files:
1. `uikit_uiscrollview_contentoffset.rs`: the bounds mirror was split into `laid_out_bounds(g, receiver)`
   (read from `ViewState.frame`) plus `sync_bounds(view, bounds)`, so the `ViewState` read happens
   before the `with_scroll` registry closure instead of inside it. Behaviour is identical; the shape
   removes a borrow of `g` held across the closure.
2. `uikit_uiscrollview_zoom.rs`: the same split — `laid_out_geometry(g, receiver) -> Option<(Size, Size)>`
   reads the frame and the offset surface's content size up front, and `sync_geometry(zoom, geometry)`
   applies it inside the closure. One behavioural nuance: if the scroll view has no `ViewState` yet
   (no `init` seen), geometry is not synced at all, where before the content size alone was still
   copied. Both cases read as defaults, so the observable answers are unchanged.
No test or assertion was modified by these edits, and neither was compiled — the verification gate run
is their first compile.

## Measured evidence
Desktop unit tests only, not device-tested, and no screenshot: nothing here draws, so there is no render
difference to measure until the host applies the content offset to child views (see Blockers).

## Blockers
- `ViewState` has no scroll fields and I do not own `lib.rs`, so offset/size/zoom live in per-module
  `thread_local` registries keyed by guest object address, not in `ViewState`. `ensure_view` still gives
  the scroll view a real `ViewState`, so it is on the layout/render path — but `to_scene` draws its
  subviews at their own frames and does not apply the content offset (no clipping/scrolling in the
  renderer). Making the scroll visually scroll needs a renderer change in `lib.rs`, outside my files.
- `setContentOffset:animated:` sets the endpoint immediately and delivers the single
  `scrollViewDidScroll:`; the intermediate frames and `scrollViewDidEndScrollingAnimation:` need an
  animation clock the runtime does not have. Same for `setZoomScale:animated:`.
- Only `scrollViewDidScroll:` is delivered. Drag/deceleration/zoom delegate callbacks need host gesture
  and animation drivers feeding `uikit_uiscrollview_delegate_callbacks::ScrollView`; the model for them
  exists and is tested, but nothing drives it yet.

## Requested integration (shared hub `crates/wineglass-frameworks/src/lib.rs`)
1. Module declarations, next to the other UIKit modules (note: they are currently absent — a concurrent
   integration pass declared ten other `uikit_*` modules but not these three):
```rust
mod uikit_uiscrollview_contentoffset;
mod uikit_uiscrollview_delegate_callbacks;
mod uikit_uiscrollview_zoom;
```
2. Class registration, with the other module registrations in `FrameworkState::new()` (directly after
   `audio_session::register_class(&mut objc);`):
```rust
                uikit_uiscrollview_contentoffset::register_class(&mut objc);
```
3. Instance hook, in the `objc_msgSend` instance branch after the existing
   `foundation_nscache::instance_message(...)` call:
```rust
                if let Some(result) = uikit_uiscrollview_contentoffset::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) =
                    uikit_uiscrollview_zoom::instance_message(&mut g, receiver, &sel_name, a, mem)
                {
                    return result;
                }
```
4. Session reset, in `reset_session_module_state()` after `foundation_nscharacterset::reset();`:
```rust
    uikit_uiscrollview_contentoffset::reset();
    uikit_uiscrollview_zoom::reset();
```
All four signatures match the existing module hooks:
`(&mut FrameworkState, receiver, &str, &StubArgs, &GuestMemory) -> Option<StubOutcome>`, and
`register_class(&mut ObjcRuntime)`.

## Exact next step
Apply the four hunks above, then run
`/tmp/wg-build.sh test -p wineglass-frameworks --offline --locked scrollview -- --nocapture` and expect
40 passed / 0 failed (37 that passed plus the three corrected expectations). Then decide whether the
renderer should apply `contentOffset` to a scroll view's subviews and clip to bounds — that is the
remaining gap between "scroll state is real" and "the screen scrolls".
