# wg_jni — wire Android-platform guest features into real JNI/UI paths

Status: **BLOCKED on verification** (2 features wired and statically reviewed, 3 blocked with
exact missing pieces). Cargo was frozen by the orchestrator at 01:17 before my first build
completed, so nothing here is compiled or test-run by me. Everything below is separated into
what is code, what is reasoned, and what is unverified.

## Scope

Five target features from the brief, each a module that existed but was **not reachable at
all**: `input_display_refresh_rate_query.rs`, `input_ime_action_key_handling.rs`,
`launcher/gesture_exclusion_settings.rs`, `launcher/localisation_scaffolding_for_launcher_strings.rs`,
`launcher/per-app_save_data_export.rs` were never declared in `src/lib.rs` (grep for their names
across `src/` returned only their own files), so the crate never compiled a line of them. They
were delivered as "decision layers" by T416/T428/T389/T386/T378 with the wiring left as patch
requests. This task is that wiring.

Registration method, and it matters: `src/lib.rs` is orchestrator-only, so each module is
declared with `#[path]` **inside the file that owns the concept** (`display.rs`, `gestures.rs`),
which is legal Rust and puts the module in the compiled tree today. Consequence for the
orchestrator: **do not also add `mod` lines for these files in `lib.rs`** — that would compile
two copies. Details under "Requested integration".

## Per-feature status

| Feature | Module | Status | Real call path now | Missing piece |
| --- | --- | --- | --- | --- |
| Refresh-rate reporting | `input_display_refresh_rate_query.rs` via `display::refresh_rate` | **WIRED (unverified)** | `platform::run` → `display::refresh_rate::publish(&app)` → JNI `Activity.getWindow().getDecorView().getDisplay().getRefreshRate()`; also re-published in `Lifecycle::Resume`; logged with the Hz | Frame pacing still consumes a hardcoded 60 Hz in `wineglass-frameworks/src/display_link.rs` — outside my files, patch in T416 and below |
| Gesture settings | `launcher/gesture_exclusion_settings.rs` via `gestures::exclusion_settings` | **WIRED (unverified)** | `launcher.json` → `gestures::load_settings` → `gestures::exclusion_rects` → `display::apply_gesture_exclusions` → JNI `View.setSystemGestureExclusionRects(List<Rect>)`, on window create and every resize | No launcher control writes `gesture_edges` yet (Settings page is `launcher_ui.rs`, not mine): file-driven only |
| IME action key | `input_ime_action_key_handling.rs` | **REJECTED (blocked)** | keyboard show/hide and text diffing are already real (`intent::set_keyboard` → Java `showKeyboard`/`hideKeyboard` → `InputMethodManager`); the action-key half has no path | `WineglassActivity.java` hardcodes `IME_ACTION_DONE` and its `onEditorAction` dismisses without a callback; `guest.rs` has no key-event entry point (`send_text` only). Both outside my files |
| Localisation | `launcher/localisation_scaffolding_for_launcher_strings.rs` | **REJECTED (blocked)** | the catalogue/lookup/persistence is real and self-contained | nothing consumes it: launcher strings are literals in `launcher_ui.rs` and the guest locale is a fixed blob in `wineglass-frameworks/src/lib.rs` (`install_locale_metadata`). Both shared hubs |
| Launcher export | `launcher/per-app_save_data_export.rs` | **REJECTED (blocked)** | the ZIP writer is real and does a real file write when called | no trigger: `launcher_ui::Action` has no export variant and the detail sheet has no button. `launcher_ui.rs` is a shared hub |

## Files changed

- `crates/wineglass-android/src/display.rs`
  - new `#[path = "input_display_refresh_rate_query.rs"] pub(crate) mod refresh_rate;`
  - new `pub(crate) fn apply_gesture_exclusions(app, settings) -> Result<usize, String>`: JNI to the
    decor view, reads `getWidth`/`getHeight`/`Resources.getDisplayMetrics().density`, builds
    `ArrayList<Rect>` from `gestures::exclusion_rects`, calls `setSystemGestureExclusionRects`.
    Guarded on `AndroidApp::sdk_version() >= 29` (the API that added the method) and returns the
    rect count so the caller can log what was actually set.
- `crates/wineglass-android/src/gestures.rs`
  - new `#[path = "launcher/gesture_exclusion_settings.rs"] pub mod exclusion_settings;`
  - new `settings_from_persisted(edges, edge_dp, band_dp)`, `load_settings(files)`,
    `exclusion_rects(settings, width, height, density)`, `SETTINGS_FILE = "launcher.json"`;
    a `PersistedChoice` serde struct that reads only the three gesture fields of the launcher's
    existing settings file (unknown fields ignored), so there is no second settings file.
  - four new tests: persisted edge mapping, rect geometry at density 3, file round-trip through
    the real `launcher.json` shape, corrupt file falling back to off.
- `crates/wineglass-android/src/launcher/prefs.rs`
  - three persisted fields on `Preferences`: `gesture_edges: u8` (0 none, 1 both),
    `gesture_edge_dp: u16`, `gesture_band_dp: u16`, defaulting to 0/24/200. Whole dp on purpose:
    keeps the `Eq` derive on `Preferences` intact and a slider needs no fractions.
- `crates/wineglass-android/src/platform.rs`
  - `run`: publishes the refresh rate once at startup and logs it.
  - `Lifecycle::Resume`: re-publishes it (adaptive panels change rate) and logs it.
  - `Lifecycle::WindowCreated` and `WindowResized`: call the new `Host::apply_gesture_exclusions`,
    which reads the settings and applies them; silent when exclusion is off.
- No shared hub was touched: no `lib.rs`, `stubs.rs`, `frameworks/lib.rs`, Cargo, workflow or
  any `packaging/java/**` file. No Java shim was needed for the two wired features — both are
  platform API calls reachable straight from JNI on the activity's own view.

## Commands run

```
git status --short ; git branch --show-current
rg -l "refresh.?rate|display.?link|ime|input.?method|..." src
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_jni /tmp/wg-build.sh test \
  -p wineglass-android --offline --locked refresh -- --nocapture
  -> error: package ID specification `wineglass-android` did not match any packages
```

That command cannot work as specified, and the reason is in the tree rather than in this task:
the root `Cargo.toml` has `exclude = ["crates/wineglass-android"]`, so `-p wineglass-android`
never matches a workspace member, and the crate's only lib target is `crate-type = ["cdylib"]`,
so it has no test target for `cargo test` anyway. Verification of this crate has to be a manifest
build from inside `crates/wineglass-android` (ndk `check`/`build`) plus a standalone `rustc
--test` harness over the module files, which is how every prior agent on these files worked
(T416, T428, T389, T386, T378). Cargo was frozen immediately after this one failure, so I ran no
further build.

## Test output excerpt

None. No test in this task has been executed. The four gesture tests and the seven refresh-rate
tests (already in the module) exist as source only; the `#[path]` registration means they are now
part of the crate's test target wherever that target can be built. Treat the table above as
"code written and hand-checked", not "passing".

## Measured evidence

Only arithmetic I checked by hand against the shipped `edge_exclusions` body
(`band = min(200,band_dp)*density`, `top = (height-band)/2`, `edge = clamp(edge_dp*density,1,width/2)`):

- `settings_from_persisted(1, 24, 200)` at 1080x2340 px, density 3.0 → `(0, 870, 72, 1470)` and
  `(1008, 870, 1080, 1470)`: 24dp = 72 px wide, 200dp = 600 px tall, centred at 870. That is the
  assertion in `exclusion_rects_follow_the_settings_and_the_density`.
- `settings_from_persisted(0, …)` and `(7, …)` are inactive → empty rect list, i.e. the default
  build behaviour of no exclusion is preserved byte-for-byte.
- Refresh rate: the module's own `guest_hz` rounds 59.940059 → 60 and 119.880119 → 120 (its tests),
  which is what the panel reports; nothing here was measured on hardware.

No device run: the installed APK is an old CI build and the phone was not usable for this task.

## Blockers

1. `wineglass-frameworks/src/display_link.rs` is `const DISPLAY_HZ: u32 = 60;` — the published rate
   reaches no pacing code. My publish is real; the consumer is not mine.
2. IME action keys need two edits outside my files: a listener + `setImeOptions` in
   `WineglassActivity.java`, and a key-event entry point in `guest.rs` (`send_text` is the only one).
3. Launcher export needs an `Action` variant and a button in `launcher_ui.rs`; localisation needs
   the same file to look strings up, plus a locale source for `install_locale_metadata` in
   `wineglass-frameworks/src/lib.rs`.
4. No launcher control writes the gesture settings, so that path is exercised only by a
   hand-written `launcher.json` today.

## Requested integration

### 1. Do not add `mod` lines for the two wired modules

`display::refresh_rate` and `gestures::exclusion_settings` are already in the crate through their
`#[path]` declarations. Adding `mod input_display_refresh_rate_query;` (as T416 asked for) or
`mod gesture_exclusion_settings;` to `lib.rs` would compile a second copy of each. If you prefer
crate-root modules, replace my `#[path]` lines and the two call sites' paths at the same time
(`crate::display::refresh_rate` → `crate::input_display_refresh_rate_query`,
`crate::gestures::exclusion_settings` → `crate::gesture_exclusion_settings`).

### 2. Give the frame pacing the published rate

`crates/wineglass-frameworks/src/display_link.rs`: replace `const DISPLAY_HZ: u32 = 60;` with a
value the host can set once at startup, e.g.

```rust
static DISPLAY_HZ: AtomicU32 = AtomicU32::new(60);
pub fn set_display_hz(hz: u32) { if hz > 0 { DISPLAY_HZ.store(hz, Ordering::Relaxed); } }
fn display_hz() -> u32 { DISPLAY_HZ.load(Ordering::Relaxed) }
```

and use `display_hz()` where the const is read (six sites per T416). Then the host needs one call
where the guest state is built: in `crates/wineglass-android/src/guest.rs`, before the framework
state is created, `wineglass_frameworks::display_link::set_display_hz(crate::display::refresh_rate::current_hz());`
(`guest.rs` is not my file).

### 3. IME action key (needs Java + guest)

`packaging/java/io/github/sebialex1/wineglass/WineglassActivity.java`: in `ensureKeyboardField`,
replace the hardcoded `imeOptions` with a call into the native side, and forward the action:

```java
field.setImeOptions(nativeImeOptions());
field.setOnEditorActionListener((v, actionId, event) -> {
    if (event == null) { nativeEditorAction(actionId); return true; }
    return false;
});
```

with `private native int nativeImeOptions();` / `private native void nativeEditorAction(int actionId);`.
The Rust side of both is `intent.rs`-shaped work I can do once the guest can say which
`UIReturnKeyType` it wants — `input_ime_action_key_handling::set_guest_return_key` needs a caller in
`guest.rs`/frameworks, and `press()` needs a key-event sink there too.

### 4. Launcher export and localisation

Both need a hook in `launcher_ui.rs`: an `Action::ExportSaveData(PathBuf)` arm next to `Action::Launch`
(in `platform.rs` I would then call `per_app_save_data_export::export(...)`), and a string lookup
replacing the literals. Neither can be done from my files without duplicating the UI.

### 5. Gesture settings control

`launcher_ui.rs` Settings page: three fields already persist (`gesture_edges`, `gesture_edge_dp`,
`gesture_band_dp` in `launcher.json`); a control writing them plus a "apply now" call to
`crate::platform`'s apply path is all that is missing for the user to reach this.

## Exact next step

Build the crate from inside `crates/wineglass-android` (not `-p`) and run the gesture and refresh
tests; if `apply_gesture_exclusions` fails to compile, the likely culprit is the `jni` 0.21
`new_object`/`get_field` signatures in `display.rs:199-231`, which I could not compile-check.
