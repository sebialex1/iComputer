# Decisions

Architecture decisions and why. Do not undo one of these without recording why
here first.

## Keep the interpreter, never execute guest code natively

The guest binary is ARM64 and so is the phone, so instruction translation is not
needed — but Android's W^X rule forbids executing code from app data, so
mapping the guest's own machine code and jumping into it is not an option, and
no JIT mapping is writable-executable. The existing Wineglass interpreter stays
the execution model on Android, unchanged. This also keeps the desktop and
Android guests on exactly the same semantics, which is what makes desktop test
results meaningful for Android.

## Custom `android-activity` host instead of winit

`winit`'s Android backend delivers `Resumed` once via `MainEvent::InitWindow`
and is built around a single event loop that cannot be restarted, so the desktop
model of "run a winit loop, tear it down, start another one for the guest" does
not port. The Android crate therefore owns its own loop over
`AndroidApp::poll_events`, and drives the shared shell directly. Rendering code
is still shared: `EmbeddedShell` in `wineglass-graphics` runs the same
`ShellApp::ui` the desktop uses, so the guest screen, status bar, touch routing
and texture upload are one implementation, not two.

## Excluded crate, separate lockfile

`crates/wineglass-android` is excluded from the root workspace. This guarantees
that adding Android-only dependencies can never change the desktop dependency
graph or root `Cargo.lock`, so `cargo test --locked --workspace` on Windows and
Linux is provably unaffected. The cost is a second lockfile, which is committed.

## Vulkan surface straight from the native window

Android hands the activity an `ANativeWindow`, so wgpu gets it as a raw
`AndroidNdkWindowHandle` with `create_surface_unsafe`. The swapchain is created
on `InitWindow`, resized on `WindowResized`, dropped on `TerminateWindow` and
rebuilt on `Resume`; that is the entire Android surface lifecycle, and it covers
rotation, pause and surface recreation without ever presenting to a stale
window.

## Launcher runs in-process; desktop launcher spawned a child

The desktop launcher launches the runtime as a separate process. That is not
viable on Android, where a launched app is a screen inside one activity, so the
guest runs in-process and the launcher hides itself while a guest is on screen.
The launcher's logic (library scan, icons, prefs, log tail) is ported from
`crates/wineglass-launcher` rather than reinvented.

## `wineglass-launcher` is not a dependency

It is a separate workspace with its own lockfile and pulls `egui-winit` with X11
and Wayland features. Depending on it from Android would drag desktop windowing
into the APK, so the Android launcher reuses its logic and data model, not the
crate.

## Java shim, and why it is not optional

`android-activity` 0.5.2 does not forward `onActivityResult`, and the Storage
Access Framework delivers its result through exactly that callback. A small Java
`WineglassActivity extends android.app.NativeActivity` therefore exists purely to
receive the picker result, copy the document into the app's import folder, and
call back into Rust. It keeps all Android callback semantics in Java and all
logic in Rust. It requires `android:hasCode="true"` in the manifest and a
`classes.dex` in the APK.

## Logs live in a file the UI reads

Desktop logs go to a terminal. On a phone there is no terminal, so the host
writes a single log file under app files and the launcher renders it, with copy
and share actions. Every honest stub and every failure writes a line there
rather than pretending to succeed.

## Surface limits must come from the adapter, not downlevel defaults

A 1080x2259 surface exceeded `wgpu::Limits::downlevel_defaults()`'s
`max_texture_dimension_2d` of 2048. `Surface::configure` then failed validation
and wgpu panicked, which aborts the process, so the app closed before drawing
anything on every modern portrait phone.

Decision: request `downlevel_defaults().using_resolution(adapter.limits())` so
resolution-dependent limits match the driver, and clamp the configured size to
`device.limits().max_texture_dimension_2d` as a belt-and-braces guard so a
stingy driver can never panic `configure`. The empty-format case now returns an
error instead of indexing `caps.formats[0]`.

Rationale for keeping downlevel defaults otherwise: this host needs nothing
beyond downlevel features, and asking for fewer capabilities is the most
portable request. Only the resolution limits were wrong for phone screens.

Caveat for future debugging: debug-profile builds of this crate abort inside
`android-activity`'s glue (`core::slice::raw::from_raw_parts` precondition check
in `WaitableNativeActivityState::new`) before our code runs. That is a
debug-assertion artifact, not a product bug. Device testing must use the release
profile, which is what CI ships.

## 2026-12-20 — library dedupe by bundle identifier

Two copies of the same IPA (a leftover in the drop folder plus the installed
copy, or two differently named downloads) produced identical tiles. The scan now
keeps one entry per `CFBundleIdentifier`: the installed copy wins over the drop
folder, then the newest file. Empty identifiers fall back to the file path so
nothing is merged by accident. The collapsed count is logged, never announced in
the UI.

## 2026-12-20 — notice bar is for failures only

The user reads the notice line as clutter when it reports routine outcomes
("imported 1 app", "log cleared", "app removed"). Those now go to the log only.
The bar still carries real problems: unreadable imports, settings that could not
be saved, failed removes and scan warnings such as a missing icon.

## 2026-12-20 — soft keyboard goes through a hidden Android EditText

`android-activity` 0.5.2 only exposes soft input for `game_activity`, and a
`NativeActivity` has no input connection, so the activity adds a 1x1 transparent
`EditText` to the window when a guest view takes focus. Its `TextWatcher` sends
the full field contents to `nativeKeyboardText`, the host forwards it to the
guest worker as `Command::Text`, and the frameworks layer writes it into the
focused `ViewState`. Keyboard visibility is driven by guest state
(`wants_keyboard`), sampled once per frame, so show/hide only happens on the
edge where focus changes.

## 2026-12-20 — UITextField is a real view kind

The frameworks layer had no text input at all: `UITextField` fell through to a
plain `UIView`. It is now its own `ViewKind::TextField` that draws its text (or a
dimmed placeholder) and understands `becomeFirstResponder`,
`resignFirstResponder`, `isFirstResponder`, `setPlaceholder:`, `insertText:`,
`deleteBackward` and `text`.

## 2026-12-20 — INTERNET permission

The manifest had no `android.permission.INTERNET`, so every guest connection
failed on device while the same code works on desktop. The permission is now
declared; the host network stack itself was already present and unchanged.
