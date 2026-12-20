# wg_uimisc (#uikit misc)

## Scope
Wire 17 `crates/wineglass-frameworks/src/uikit_*.rs` modules into the real
`objc_msgSend` dispatch so a guest message reaches module state (ViewState / layer /
geometry / gesture / segment / pasteboard / style), following the existing
`class_message` / `instance_message` per-module convention in `lib.rs`. Owned files: the 17
`uikit_*.rs` modules only. `lib.rs` was orchestrator-owned; the hook/field patch needed for
this work is reproduced verbatim under "Requested integration" below (the orchestrator had
already applied an equivalent patch to the working tree when I was told to stop touching
`lib.rs`, so the tree contains these hooks; see line numbers at the end of that section).

## Status: all code in the tree, verification frozen
All code fixes below are applied in the working tree. The orchestrator ordered an immediate
Cargo freeze (30-minute shared build-lock queues) before a clean `cargo check -p
wineglass-frameworks` / `cargo test -p wineglass-frameworks uikit` could be captured, so the
compile/test evidence in this document is *static reasoning + earlier compiler rounds*, not a
final green run. The single verification gate is the orchestrator's. Status per module is
therefore reported honestly as WIRED-without-final-run (ledger: PARTIAL) or REJECTED.

## Per-module table
| module | status | dispatch / state | note |
|---|---|---|---|
| uikit_calayer_geometry.rs | WIRED (unverified run) | `instance_message(g,recv,sel,a)` hooked in instance chain; `reset()` in reset_session_module_state | CALayer frame/bounds/position/anchor state in module registry |
| uikit_uiappearance_proxy.rs | WIRED (unverified run) | `class_message(g,cls,sel,a,mem)` + `instance_message(...)` hooked; `AppearanceBook` field `appearance` on FrameworkState | proxy records + appearance application |
| uikit_uigesturerecognizer_long_press.rs | WIRED, PARTIAL behaviour | `instance_message(g,recv,sel,a)` hooked, `reset()` wired | registration, minimumPressDuration/numberOfTouchesRequired and `addTarget:action:` stored; no touch path routes touches to recognizers (`touch.rs` only serves UIResponder), so the stored target/action cannot be fired from a synthesized press today |
| uikit_uiimage_stretchable.rs | WIRED (unverified run) | `instance_message(...)` hooked; `Stretchable` field `image_stretch` | cap insets + resizable-image derivation |
| uikit_uipagecontrol.rs | WIRED (unverified run) | `instance_message(g,recv,sel,a)` hooked, `reset()` wired | numberOfPages/currentPage/indicator colours |
| uikit_uipasteboard_strings.rs | WIRED (unverified run) | `class_message(...)` + `instance_message(...)` hooked, `reset()` wired | UIPasteboard string get/set/type list |
| uikit_uiscreen_brightness.rs | WIRED (unverified run) | `instance_message(g,recv,sel,a)` hooked, `reset()` wired; static `Mutex<BrightnessState>` registry (no FrameworkState field needed) | brightness + setBrightness: |
| uikit_uiscreen_scale.rs | WIRED (unverified run) | `class_message(...)` + `instance_message(...)` hooked | UIScreen scale/native scale |
| uikit_uisegmentedcontrol.rs | WIRED (unverified run) | `instance_message(g,recv,sel,a)` hooked, `reset()` wired | segment titles/widths/selected index model |
| uikit_uiuserinterfacestyle.rs | WIRED (unverified run) | `class_message(...)` + `instance_message(...)` hooked; `Styles` field `ui_style` | overrideUserInterfaceStyle + UITraitCollection |
| uikit_cabasicanimation.rs | REJECTED | none | no layer-animation association or presentation state exists in FrameworkState; wiring it would fake animation timing. Needs a hub-level CALayer animation model first. |
| uikit_coregraphics_context_state.rs | REJECTED | none | CGContext is a C API with no ObjC receiver; the dispatch chain only sees `objc_msgSend`, so there is no reachable selector path. |
| uikit_coregraphics_gradients.rs | REJECTED | none | same: `CGGradientCreate*` are plain C functions, not selectors. |
| uikit_coregraphics_path_fill.rs | REJECTED | none | same: `CGContext*Path` are plain C functions; no receiver to key state on. |
| uikit_uiview_frame_bounds.rs | REJECTED (already covered elsewhere) | inline in lib.rs | frame/bounds are already answered inline against `g.views` (`set_view_frame_from_fp`, ViewState); moving them into a module would be a hub-owned refactor, not a wiring. |
| uikit_uiwebview_load_request.rs | REJECTED | none | no WebView surface or `UIWebViewDelegate` callback path exists to deliver load results; wiring only the request store would be dead state. |
| uikit_uicontentsizecategory.rs | REJECTED | none | the API surface is constants/typedefs (`UIContentSizeCategory*`), not selectors; no reliable dispatch entry point. |

Wired count: 10 dispatch-wired modules (9 fully, 1 with a documented behavioural gap:
long-press). 7 modules rejected with reasons above.

## Code fixes applied in my own files (post-correction)
1. `uikit_uiappearance_proxy.rs` – E0364: the private `mod guest` handlers are now
   `pub(crate) fn class_message` / `pub(crate) fn instance_message` (lines ~429/465), so the
   `#[cfg(not(wg_standalone_core))] pub(super) use guest::{class_message, instance_message};`
   re-export (line ~909) is legal and `lib.rs` can call them. Re-export visibility
   (`pub(super)`) is narrower than item visibility (`pub(crate)`), which is what the compiler
   requires.
2. `uikit_uiscreen_brightness.rs` – removed the dead `#[cfg(not(wg_standalone_core))] mod guest
   { … }` block (79 lines) that referenced the non-existent `g.screen_brightness`; `lib.rs`
   calls the module's 4-argument static-registry `instance_message` instead, so no
   FrameworkState field was needed and `lib.rs` needed no new brightness field. The live
   entry point is `instance_message(g, receiver, sel, a)` at line ~487 with `reset()` at ~480.
3. `uikit_uisegmentedcontrol.rs` – fixed a garbled test assertion to
   `assert_eq!(control.width_for_segment(99), Some(SegmentWidth::Auto));` (pin clamps to the
   last segment, which is auto) and the dispatch default
   `SegmentedControl::new(Vec::<String>::new())` so the generic `new<I, S>` infers.

## Static verification performed after the freeze (no cargo)
Signature/visibility cross-check of every hook against `lib.rs` call sites:
- 4-arg (`&mut g, receiver, &sel_name, a`): calayer_geometry:373, uipagecontrol:354,
  uiscreen_brightness:487, uisegmentedcontrol:571, uigesturerecognizer_long_press:602 —
  all `pub(super) fn instance_message`, matches `lib.rs:2948..2985`.
- 5-arg (`…, a, mem`): uipasteboard_strings class:379/instance:415, uiscreen_scale
  class:227/instance:255, uiappearance_proxy class/instance (re-exported), uiimage_stretchable
  instance:370 (`pub(super) use host::instance_message;`), uiuserinterfacestyle
  instance:340/class:393 (`pub(super) use host::{class_message, instance_message};`).
  `mem` at those `lib.rs` sites is `&mut GuestMemory` (from `stub_handler(move |a, mem, _|`),
  `wineglass-runtime/src/stubs.rs:124`), which satisfies both `&mut GuestMemory` and
  `&GuestMemory` parameters by reborrow.
- `reset()` present as `pub(super) fn` for all six modules `lib.rs` resets at ~5706.
- FrameworkState fields referenced by these modules still exist in the working tree:
  `ui_style` (lib.rs:326, `uikit_uiuserinterfacestyle::Styles` — `#[derive(Debug, Default,
  Clone)]`, `pub(super) struct`), `image_stretch` (328, `Stretchable`, same derives/visibility),
  `appearance` (330, `AppearanceBook`, `#[derive(Debug, Clone, Default)] pub struct`). All three
  are Clone + Default, so `#[derive(Debug, Default, Clone)] pub struct FrameworkState` holds.
Note: a concurrent hub edit during this session deleted a different FrameworkState field
(not one of mine); my three fields were re-checked present after the freeze notice.

## Test evidence
No clean green run is available: the targeted command
`/tmp/wg-build.sh test -p wineglass-frameworks --offline --locked uikit -- --nocapture`
was queued behind the shared flock and then cancelled by the cargo freeze. Earlier compiler
rounds (shadow tree, same source) reported the E0364 / E0603 / E0609 / E0308 / E0283 errors
that fixes 1–3 above address; nothing newer has been observed. Do not read this section as a
passing result — the orchestrator's gate is authoritative.

## Blockers
- Build-lock starvation made in-tree verification impossible inside the task window.
- Long-press action delivery needs a touch path that routes `touchesBegan/Moved/Ended` into
  `UIGestureRecognizer` objects; `touch.rs` has none today (it only serves `UIResponder`).
- 7 modules have no reachable backing state/API (see table); they need hub-level models
  (CALayer animation/presentation, CGContext objects, WebView surface) before they can be wired
  honestly.

## Exact next step
Orchestrator: run `/tmp/wg-build.sh check -p wineglass-frameworks --offline --locked` then
`/tmp/wg-build.sh test -p wineglass-frameworks --offline --locked uikit -- --nocapture`; the
three fixes above are the ones expected to clear the compile errors; if any uikit test fails,
it is in module-internal test code, not in the dispatch glue.

## Requested integration (exact patch for lib.rs — already applied in tree)
Insertion points: `mod` list after `mod touch;`, fields after `pub decimals: HashMap<u64, String>,`,
class hooks before `match sel_name.as_str() { "alloc" | "new" =>`, instance hooks before
`match sel_name.as_str() { "initWithAPI:" if …`, resets after `foundation_nsmeasurement::reset();`.
Present in the working tree at: mods 90–99, fields 326/328/330, class hooks 2265–2280,
instance hooks 2948–2985, resets 5706–5711.

```diff
--- /tmp/lib.rs.pre	2026-12-21 00:44:45.314011324 +0200
+++ /home/mxxme/wg-uimisc-shadow/crates/wineglass-frameworks/src/lib.rs	2026-12-21 00:44:45.407864428 +0200
@@ -86,6 +86,16 @@
 mod streams;
 mod system_reachability;
 mod touch;
+mod uikit_calayer_geometry;
+mod uikit_uiappearance_proxy;
+mod uikit_uigesturerecognizer_long_press;
+mod uikit_uiimage_stretchable;
+mod uikit_uipagecontrol;
+mod uikit_uipasteboard_strings;
+mod uikit_uiscreen_brightness;
+mod uikit_uiscreen_scale;
+mod uikit_uisegmentedcontrol;
+mod uikit_uiuserinterfacestyle;
 mod uikit_uiscrollview_contentoffset;
 mod uikit_uiscrollview_delegate_callbacks;
 mod uikit_uiscrollview_zoom;
@@ -315,6 +325,12 @@
     pub ui_action_contexts: HashMap<u64, u64>,
     /// `NSDecimalNumber` object id -> string representation.
     pub decimals: HashMap<u64, String>,
+    /// Interface-style model behind `overrideUserInterfaceStyle` / `traitCollection`.
+    ui_style: uikit_uiuserinterfacestyle::Styles,
+    /// Stretchable-image cap-inset model behind `UIImage` resizable selectors.
+    image_stretch: uikit_uiimage_stretchable::Stretchable,
+    /// `UIAppearance` proxy records.
+    appearance: uikit_uiappearance_proxy::AppearanceBook,
     /// `NSDate` object id -> Unix timestamp seconds (f64).
     pub dates: HashMap<u64, f64>,
     /// `NSDateFormatter` object id -> formatter state.
@@ -2245,6 +2261,21 @@
                             return StubOutcome::Return(result);
                         }
                     }
+                    if let Some(result) =
+                        uikit_uiappearance_proxy::class_message(&mut g, &cls_name, &sel_name, a, mem)
+                    {
+                        return result;
+                    }
+                    if let Some(result) =
+                        uikit_uiscreen_scale::class_message(&mut g, &cls_name, &sel_name, a, mem)
+                    {
+                        return result;
+                    }
+                    if let Some(result) = uikit_uipasteboard_strings::class_message(
+                        &mut g, &cls_name, &sel_name, a, mem,
+                    ) {
+                        return result;
+                    }
                     match sel_name.as_str() {
                         "alloc" | "new" => {
                             let Some(obj) = allocate_objc_instance(&mut g, mem, &a.addr_names, &cls_name) else {
@@ -2908,6 +2939,56 @@
                 if let Some(result) = bundle_file_manager::instance_message(&g, receiver, &sel_name, a, mem) {
                     return result;
                 }
+                if let Some(result) =
+                    uikit_calayer_geometry::instance_message(&mut g, receiver, &sel_name, a)
+                {
+                    return result;
+                }
+                if let Some(result) =
+                    uikit_uiappearance_proxy::instance_message(&mut g, receiver, &sel_name, a, mem)
+                {
+                    return result;
+                }
+                if let Some(result) =
+                    uikit_uiimage_stretchable::instance_message(&mut g, receiver, &sel_name, a, mem)
+                {
+                    return result;
+                }
+                if let Some(result) = uikit_uiuserinterfacestyle::instance_message(
+                    &mut g, receiver, &sel_name, a, mem,
+                ) {
+                    return result;
+                }
+                if let Some(result) =
+                    uikit_uiscreen_scale::instance_message(&mut g, receiver, &sel_name, a, mem)
+                {
+                    return result;
+                }
+                if let Some(result) =
+                    uikit_uiscreen_brightness::instance_message(&mut g, receiver, &sel_name, a)
+                {
+                    return result;
+                }
+                if let Some(result) = uikit_uipasteboard_strings::instance_message(
+                    &mut g, receiver, &sel_name, a, mem,
+                ) {
+                    return result;
+                }
+                if let Some(result) =
+                    uikit_uipagecontrol::instance_message(&mut g, receiver, &sel_name, a)
+                {
+                    return result;
+                }
+                if let Some(result) =
+                    uikit_uisegmentedcontrol::instance_message(&mut g, receiver, &sel_name, a)
+                {
+                    return result;
+                }
+                if let Some(result) = uikit_uigesturerecognizer_long_press::instance_message(
+                    &mut g, receiver, &sel_name, a,
+                ) {
+                    return result;
+                }
                 match sel_name.as_str() {
                     "initWithAPI:" if g.objc.object_class(receiver)==Some("EAGLContext") => {
                         if a.args[2]!=2 { return StubOutcome::Return(0); }
@@ -5625,6 +5706,12 @@
     foundation_nsshadow::reset();
     foundation_nssortdescriptor::reset();
     foundation_nsmeasurement::reset();
+    uikit_calayer_geometry::reset();
+    uikit_uipagecontrol::reset();
+    uikit_uisegmentedcontrol::reset();
+    uikit_uiscreen_brightness::reset();
+    uikit_uigesturerecognizer_long_press::reset();
+    uikit_uipasteboard_strings::reset();
     foundation_nscharacterset::reset();
     uikit_uiscrollview_contentoffset::reset();
     uikit_uiscrollview_zoom::reset();
```

Note: if a concurrent hub edit removed these hooks, this diff is the exact text to re-apply;
it touches nothing outside the five insertion regions listed above.
