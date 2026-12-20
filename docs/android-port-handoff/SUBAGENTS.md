# Subagents

Ownership is exclusive. Orchestrator owns STATUS/BLOCKERS/EVIDENCE/DECISIONS/SUBAGENTS/README, all shared hubs
(crates/wineglass-runtime/src/stubs.rs, crates/wineglass-frameworks/src/lib.rs, Cargo.toml/lock, workflows) and commits.
Shared rules: AGENT_BRIEF.md. Each agent's log: agents/<task_name>.md.

## Wave 2026-12-20 night (30 agents)

| # | task_name | Owns (exclusive) |
|---|-----------|------------------|
| 1 | net_discrimination | read-only log analysis; new tools/net_probe_notes only in its log |
| 2 | entropy_stubs | crates/wineglass-runtime/src/stubs/entropy.rs (new), posix_bundle_io.rs urandom section |
| 3 | foundation_http | crates/wineglass-frameworks/src/foundation_http.rs |
| 4 | guest_tls_audit | crates/wineglass-runtime/src/stubs/guest_tcp*.rs, guest_addrinfo.rs, net_extra.rs |
| 5 | cpu_hotloops | crates/wineglass-runtime/src/cpu.rs (not cpu/pthreads.rs) |
| 6 | block_cache | crates/wineglass-runtime/src/cpu/block_cache.rs (new) + cache hooks in cpu/ except pthreads.rs |
| 7 | memory_fastpath | crates/wineglass-runtime/src/memory.rs |
| 8 | jit_spike | docs only + crates/wineglass-runtime/src/jit_spike/ (new, not wired) |
| 9 | vulkan_pacing | crates/wineglass-graphics/src/{shell,resident_present,frame_profile}.rs |
| 10 | gles_present_audit | crates/wineglass-frameworks/src/gles.rs, gles/** |
| 11 | viewport_display | crates/wineglass-android/src/display.rs |
| 12 | lifecycle_surface | crates/wineglass-android/src/{renderer,platform}.rs |
| 13 | audio_latency | crates/wineglass-host/src/{audio_aaudio,audio_output}.rs |
| 14 | audio_cpu | crates/wineglass-host/src/audio_bridge.rs, crates/wineglass-android/src/audio.rs, frameworks audio_queue*.rs/audio_unit.rs |
| 15 | touch_mapping | crates/wineglass-android/src/touch.rs, crates/wineglass-frameworks/src/touch.rs |
| 16 | gestures | crates/wineglass-android/src/gestures.rs (new) + Java gesture shim under packaging/java/**/Gesture*.java (new) |
| 17 | keyboard_ime | packaging/java/**/Input*.java, crates/wineglass-android/src/intent.rs |
| 18 | ui_library | crates/wineglass-android/src/launcher/library*.rs (and files in launcher/ it creates named library_*) |
| 19 | ui_settings | crates/wineglass-android/src/launcher/settings*.rs |
| 20 | ui_sheet_logs | crates/wineglass-android/src/launcher/{sheet,logs}*.rs, logfile.rs |
| 21 | objc_unresolved | crates/wineglass-objc/** , crates/wineglass-android/src/guest.rs |
| 22 | frameworks_matrix | docs matrix + new crates/wineglass-frameworks/src/matrix_*.rs |
| 23 | arm64_coverage | crates/wineglass-runtime/src/cpu/decode*.rs, cpu/exec*.rs (new/existing files other than block_cache.rs, pthreads.rs) |
| 24 | libc_printf_math | crates/wineglass-runtime/src/stubs/{stdio_extra,printf*,math*}.rs |
| 25 | posix_fileio | crates/wineglass-frameworks/src/{posix_bundle_io,bundle_file_manager}.rs (except urandom section), host app_storage.rs |
| 26 | dispatch_pthread_sysctl | crates/wineglass-runtime/src/cpu/pthreads.rs, stubs/procinfo.rs |
| 27 | cxx_exceptions | crates/wineglass-runtime/src/stubs/unwind*.rs (new) |
| 28 | foundation_strings | crates/wineglass-frameworks/src/{foundation_data,foundation_format,nsdata_storage,c_strings}.rs |
| 29 | crash_diagnostics | crates/wineglass-android/src/{lib,appdata}.rs, crates/wineglass-host/src/lib.rs |
| 30 | ci_release | .github/workflows/**, scripts/**, crates/wineglass-android/{build.rs,packaging/**} except java Input*/Gesture* |

Status per agent: updated by orchestrator as DONE/BLOCKED messages arrive (see STATUS.md).
Previous streams (launcher_ui, guest_runtime, android_build, ...) are retained below.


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
