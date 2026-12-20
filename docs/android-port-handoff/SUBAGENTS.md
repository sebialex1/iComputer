# Subagents

One section per work stream. File ownership is exclusive: no two streams edit the
same files. The orchestrator integrates and runs final verification.

## launcher_ui — reported

Owns: `crates/wineglass-android/src/launcher_ui.rs`,
`crates/wineglass-android/src/launcher/**`.

Task: port the desktop launcher's logic (library scan, bundled icons, prefs, log
tail) to Android, then redesign it as a minimal dark liquid-glass UI: app icon
and name only, no cards with borders everywhere, no fake stats, no badges, no
counts, no duplicated buttons, folders grouped by source, settings gear always
reachable, import action obvious. All actions must work or be honestly stubbed
with a log line.

Result: reported. Ported the desktop launcher's library, icon (including Apple
CgBI PNG decode), log tail and preference logic rather than reinventing it;
rewrote the UI for touch with the desktop blockers cited per line (no keyboard
TextEdit, no hover menus, no native file dialogs). Verified: crate compiles and
links for arm64, 8 logic tests pass in a desktop harness, and the UI renders
offscreen from the real code with real IPA bundles (previews in `agents/`).
Reported honestly as not done: device behaviour of clipboard/share, per-app
"clear data" (logs and shows a notice, no host API yet), commit SHA in About
(no build script), and a runtime settings panel it declined to fake.

## guest_runtime — reported

Owns: `crates/wineglass-android/src/guest.rs`,
`crates/wineglass-android/src/audio.rs`,
`crates/wineglass-host/src/audio_aaudio.rs`,
`crates/wineglass-host/src/audio_bridge.rs` (routing and module declaration only).

Task: port the CLI's guest run sequence so an imported app runs in-process, feed
frames through `FrameMailbox` into `EmbeddedShell`, route the surface pointer
sink to guest touch input, and provide an AAudio sink without changing Windows
behaviour.

Result: reported. Ported the CLI's full guest sequence (bundle validation,
Mach-O parse, stub installation, classlist indexing, initialisation, run, then a
worker producing frames and consuming touch), added the AAudio sink and wired
the audio bridge's Android arm. Verified: debug build links, `libaaudio.so`
appears as a needed library, AAudio entry points resolve at link time, and the
audio module type-checks under `--release`. Not verified: AAudio has never been
executed — no device — and is gated off by default. This stream is why every
build must pass `-P 26`.

## android_build — running

Owns: `.github/workflows/android.yml`, `scripts/**`,
`crates/wineglass-android/packaging/**`, `docs/ANDROID.md`.

Task: build the APK without Gradle (aapt2, zipalign, apksigner), package
`libwineglass_android.so` at `lib/arm64-v8a/`, debug-sign it, and wire a GitHub
Actions workflow that uploads the APK as artifact `Wineglass-Android-arm64` on
push to `android-port` and on `workflow_dispatch`.

Result: reported. Built the APK without Gradle (cross-compile, javac+d8,
aapt2, zipalign, apksigner, then self-verification of signature and badging),
plus the CI workflow and docs. Verified locally end to end and in CI. Delivered
the manifest requirement exactly:
move to `android:hasCode="true"` with activity
`io.github.sebialex1.wineglass.WineglassActivity` and compile
`packaging/java/**` into `classes.dex`, because the SAF Java shim needs it.

## intent_saf — reported

Owns: `crates/wineglass-android/src/intent.rs`,
`crates/wineglass-android/packaging/java/**`.

Files changed: `intent.rs` (real SAF picker, clipboard, share, four JNI exports),
`packaging/java/io/github/sebialex1/wineglass/WineglassActivity.java` (new).

Verified: arm64 build green; Java compiles against `android-34/android.jar`;
`javap` confirms `nativePickResult(Ljava/lang/String;)V` and
`nativeShareResult()V`; `llvm-nm` confirms all four `Java_..._WineglassActivity_*`
symbols are exported from the built `.so`.

Not verified: anything requiring a device — picker opening, a provider returning
a `Uri`, the copy landing in the import folder, clipboard content, share chooser.

Notes worth keeping: the Java class needs
`static { System.loadLibrary("wineglass_android"); }` because AOSP `NativeActivity`
dlopens the library directly and never calls `System.loadLibrary`, so a subclass's
native methods do not bind without it. The copy runs on a worker thread to avoid
an ANR on large IPAs.
