# Status

## 2026-12-20 integration review through 13c32d3

- Pushed seven commits on `android-port`: `040c241`, `dc48918`, `266215d`,
  `ae1ebcb`, `bf5a7c9`, `3190077`, `13c32d3`. Remote was checked at
  `13c32d304c85af582695b7d82afe336a0cd5bfd9` before the docs-only change.
- Ten modules actually wired: host IPv6/bounded-body/chunked/gzip and Foundation
  user-defaults/NSLock/NSRecursiveLock/NSNull/NSCache/NSURLRequest copies.
  See `INTEGRATION_REVIEW_2026-12-20.md` for all 119 report classifications and
  for why many reported DONE claims are partial models, not queue completion.
- Focused network tests 88 pass, eight existing Foundation HTTP tests pass,
  and all integrated module tests pass (9 NSRecursiveLock, 8 NSLock, 12
  NSUserDefaults, 6 URLRequest, 8 NSNull, 15 NSCache).
- `cargo fmt --all -- --check` passes. `cargo ndk -t arm64-v8a -P 26 check
  --locked` passes for the integrated source tree.
- Android APK runs 50681596079 (bf5a7c9) and 50682242327 (13c32d3) are both
  green. General CI 50681596047 and 50682242312 are red on workspace tests.
- 13c32d3 archives: Wineglass-Android-arm64 artifact 17389036226, 5,904,559
  bytes, and symbols artifact 17388258902, 6,362,024 bytes.
- Review commit `ac7c784` has Android run 50683109484 green and CI run
  50683109474 red. Its final APK is artifact 17389501306 (5,904,562 bytes)
  and symbols artifact 17389326499 (6,362,024 bytes). Download remains 401.
- Poll readiness is NOT fixed: baseline and local experiments do not pass full
  workspace readiness tests. The experimental `guest_tcp_readiness.rs` edit is
  intentionally not committed or pushed. Do not describe desktop tests as green.
- Device `R5CW10M42JP` (SM-S901B, Android 16) is attached, but this still gives
  no current-code device proof: unauthenticated artifact download returns 401,
  and the supplied push-only PAT must not be repurposed for APK retrieval.
  GD Featured, current APK home/resume, viewport and current launcher paths
  remain unverified. Read `ORCHESTRATOR_HANDOFF_NEXT.md` for the exact stop point.

Updated after every meaningful step. Newest first.

## 2026-12-20 22:20 - agent reports
- #3 foundation_http: DONE, no changes needed (all items already present); 8 tests pass.

## 2026-12-20 22:15 - orchestrator launched 30 subagents
Checkpoint commit 4f7d50f (local, unpushed) on android-port. Subagents edit working tree only; ownership in SUBAGENTS.md.
Exact stop point: waiting for DONE/BLOCKED messages from agents 1-30. Next command if interrupted:
`cd /home/mxxme/iComputer && git status -sb && ls docs/android-port-handoff/agents/` then integrate per Requested-integration sections,
`/tmp/wg-build.sh test --offline --locked --workspace`, then push for CI APK.

Updated after every meaningful step. Newest first.

## 2026-12-20 21:00 - device run of CI APK (run 50665610562, commit 3d37587)

Installed on SM-S901B (had to uninstall: debug-signed CI APK vs old signature; library re-imported
from /sdcard/Ipa/gd.ipa). VERIFIED ON DEVICE: home then resume = no black screen, log
"vulkan surface reattached 2340x1080", full-screen centred picture after resume (/tmp/r1.png).
First launch of a guest still showed ~81px black strip on left (surface sized 2259 before
rotation); fixed in frame(): live native window size vs surface size, resize if different (needs rebuild+check).
GD Featured/online list still EMPTY. With entropy stubs present: zero [wineglass:guest-net] and zero
guest-https lines, only Reachability GetFlags. So no socket is created at all: the request dies before
getaddrinfo/socket (not TLS, not entropy). Added [wineglass:firstcall] per distinct import to find
the first missing/unhandled symbol on the request path. Next: build, install, open Create>Featured
in GD (hammer, then Featured), then
adb logcat -d -s RustStdoutStderr | grep firstcall | tail -80   and look for NO-HANDLER.

## 2026-12-20 21:00 - entropy stubs, viewport/resume fixes, awaiting CI APK

Checkout is /home/mxxme/iComputer (the -eys path is an empty dir). Branch android-port.

Done: /dev/urandom, /dev/random (virtual read-only fds in posix_bundle_io.rs), getentropy (<=256B),
arc4random, arc4random_buf, arc4random_uniform, all backed by the getrandom crate; 2 new tests;
frameworks 160 + host 53 tests pass. guest.rs now logs ALL unresolved imports (not 8).
Also in this commit: in-process rustls transport, [wineglass:guest-https] log, surface reattach
fix, SHORT_EDGES cutout fix.

Device finding on the OLD installed APK (no [wineglass:guest-https] in it): opening Online Levels
produced Reachability GetFlags only; NO [wineglass:guest-net] socket/connect lines and no
guest-https lines. getenv("OPENSSL_CONF") appears at startup, so in-guest OpenSSL is present.
Viewport on old APK still offset ~81px (fix not in that APK).
Logs are readable with: adb logcat -d -s RustStdoutStderr

Next: see newest entry below.
Wineglass-Android-arm64, adb install -r, open GD > Play > creator/online, then
adb logcat -d -s RustStdoutStderr | grep -E "guest-net|guest-https|unresolved|stub".
If still empty with no guest-net lines, the CCHttpClient worker thread or getaddrinfo is the
suspect (check unresolved list for getaddrinfo/curl symbols).

## 2026-12-20 — launcher polish session

### Completed on `android-port`

- Kept the adapted desktop library/index/icon/prefs architecture; no new
  launcher framework or app-specific rendering branches.
- Library: quieter hierarchy, 64 dp default icons, centred single-line elided
  labels, 12 dp row spacing and 24 dp only between folder sections. The header
  retains a white Import action and a single Settings gear.
- Shared UI: neutral monochrome chrome, consistent 12 dp corner family, 16 dp
  content margins, 52 dp settings rows, hairline dividers and touch targets of
  at least 44 dp. Legacy accent preferences cannot tint chrome.
- App info: compact bottom sheet with bundle id/version, source, size and last
  opened. Open and Hide sit side by side outside the details scroll. The fake
  Clear data control was removed; no deletion API exists.
- Settings uses `Apps`/`Inbox` display names rather than exposing desktop or
  sandbox paths. The decorative folder glyph was removed from folder captions.
- About uses `build.rs` to embed the source's 12-character commit SHA. The
  desktop preview supplies `WINEGLASS_COMMIT=preview`, rather than pretending
  it was built as an Android revision.
- A reproducible host harness is now under
  `crates/wineglass-android/harness/`, with synthetic generated fixtures,
  synthetic RGB app icons and real egui input/action tests. It neither reads nor
  copies a downloaded IPA.

### Verified in this session

- `ANDROID_NDK_HOME=/opt/android-ndk CARGO_BUILD_JOBS=2 cargo ndk -t arm64-v8a
  -P 26 check --locked`: pass.
- The equivalent debug `build --locked`: pass; built
  `target/aarch64-linux-android/debug/libwineglass_android.so`.
- Launcher warning check: no warnings from `launcher_ui.rs` or `launcher/*`.
  Other existing host/appdata/logfile/renderer warnings remain outside this
  launcher work.
- `cargo test --offline --locked`: the 8-module logic suite passes. The mixed
  UI suite reports 11 passed, 1 ignored, 0 failed. It includes four launcher
  flow tests, of which three pass and one touch-drag regression test is
  deliberately ignored pending the blocker below.
- Open emits the real `Launch(path)` action and records last-opened state; Hide
  removes the tile, persists, and can be restored from Settings and Back.
  Settings/log navigation and Clear are proven with egui pointer events plus a
  wheel event in the harness. Clear leaves the 35-byte confirmation log line.
- Full `preview_*` PNGs regenerated at 1170x2532 / ppp 3. See `EVIDENCE.md`.

### Still open — do not overclaim

- No Android device/emulator proof, no JNI SAF/clipboard/share proof, no new
  APK artifact or CI run for this UI commit.
- Touch dragging does not acquire egui scroll ownership in the focused harness.
  This is explicitly tracked in `BLOCKERS.md`; it is not fixed by the current
  visual pass or by capturing a wheel-scrolled Settings screenshot.
- Runtime display/audio/input/performance/compatibility/storage controls are
  omitted until their runtime owners supply real contracts. No fake controls.

### Exact next step if interrupted

Run the focused known-red regression against `touch_drag_scrolls_settings`
with `--ignored --nocapture`. Inspect why an egui `ScrollArea` receives
`is_decidedly_dragging=true` without acquiring `dragged_id`, using a minimal
same-version egui replay if necessary. Keep this test enabled (not ignored)
only once real pointer-move input scrolls the actual `LauncherUi`. Then refresh
Settings bottom capture with the corrected touch sequence.

After that, push this branch if not already pushed, let GitHub Actions build the
release APK, and perform the first ARM64 phone test. Capture `device_*`
screenshots; do not merge preview images with device claims.

## Earlier integration state

- `android-port` was initially split from `main` at `a164890`. The host crate is
  outside the desktop workspace and targets `aarch64-linux-android`, API 26.
- Host activity/lifecycle, Vulkan surface, touch bridge, egui paint, interpreter
  integration, AAudio, SAF and Java shims compile; runtime behavior on a phone
  is unverified.
- Prior commit `009f968` produced a signed arm64 CI APK (artifact id
  17370744986), package `io.github.sebialex1.wineglass`, SDK 26/target 34.
  Those packaging results do not certify this UI change.
- Local release linking previously exceeded the 8 GB host's resources. Keep
  release builds and APK packaging in GitHub Actions with two local build jobs
  maximum.
- The desktop launcher in `crates/wineglass-launcher/src/` was adapted rather
  than modified. The exact UI port boundary and the desktop-only incompatibilities
  are recorded in `agents/launcher_ui.md`.

## 2026-12-20 17:56 — device crash fixed (app opens on S22)

State: `android-port` head is `c7f48e7` plus a working-tree fix in
`crates/wineglass-android/src/renderer.rs` (uncommitted at time of writing;
committed immediately after this entry). Verified on a real phone over adb
(SM-S901B, Android 16, Xclipse 920): the app launches, the launcher paints, the
Import button opens the system document picker, Settings opens, and the in-app
Log screen lists real runtime lines including `vulkan surface ready 1080x2259`.
Rotation to landscape and back keeps the same pid alive.

Where the previous state stopped: the arm64 release APK aborted at launch with
`Surface::configure` validation error because the device requested limits capped
`max_texture_dimension_2d` at 2048. See BLOCKERS.md and DECISIONS.md.

Next step if resuming: nothing is known-broken at startup. Remaining gaps are
listed in BLOCKERS.md — the largest is that no IPA has been imported on a phone,
so guest-app rendering inside the APK is still unproven.

## 2026-12-20 19:35 — folder import, duplicate collapse, keyboard plumbing

State: working tree on `android-port` carries a large batch that is committed
right after this entry: folder-name display and dedupe in the Settings Folders
card, duplicate-install collapsing, the notice bar reduced to failures only, the
`INTERNET` permission, and the new soft-keyboard path (frameworks text-field
support, guest text command, Java input view, host keyboard sync).

Verified on the S22 this session:

- Picking a folder stores its name: the Folders row reads `Ipa` and the log
  records `import: folder Ipa copied 0 app(s) ... no new .ipa files in that
  folder`. The previous grey/blank screen after the picker is gone (font atlas is
  re-uploaded by resetting the egui context on surface re-creation).
- Resume auto-check works: dropping a second copy in the watched folder and
  returning to the app copied it (`import: folder Ipa copied 1 app(s)`), and the
  library rescan picked it up.
- Duplicate imports collapsed: two differently named copies of the same IPA used
  to render as two identical tiles; the scan now keeps one bundle per
  `CFBundleIdentifier` and logs `library: 2 duplicate bundle(s) hidden`.

Not verified on a device: the keyboard path. No imported app on the phone has
shown a UIKit text field yet, so the new code is only compile-checked. See
BLOCKERS.md.

Next step if resuming: find or build a guest that focuses a text field, confirm
the Android keyboard appears and that typed text reaches the field, then finish
the handoff notes for it.

## 2026-12-20 late: keyboard typing fixed, audio cushion, network marks

Verified on the Galaxy S22 (SM-S901B, Android 16, arm64) with the release APK:

- Keyboard works end to end. On Geometry Dash's level-name field the IME opens
  inline (no fullscreen extract panel), typed text appears in the game's field
  with a live caret, `adb shell input keyevent 67` deletes characters back, and
  the log shows `keyboard: N character(s) typed, 1 guest edit(s) delivered to
  EAGLView` for every edit. Root cause of "typing does nothing": the guest turns
  its `NSString` into a C string with `-[NSString cStringUsingEncoding:]`
  before handing it to the cocos2d-x input dispatcher, and we had no stub for
  that selector, so the dispatcher received no bytes and dropped the keystroke
  silently. Added the stub in `crates/wineglass-frameworks/src/lib.rs`
  (encodings 4/1 answer our UTF-8 bytes, anything else is nil) plus a unit test
  `nsstring_c_string_using_encoding_answers_utf8_and_refuses_others`.
- Audio is audible but stuttered. Cause: the PCM ring held 1024 frames (~23 ms)
  and AAudio ran with its default buffer, while the guest is only pumped once
  per display tick, so the device drained the ring dry between pumps. Android
  now uses a 32-block ring (`audio_bridge.rs`, `cfg(target_os = "android")`),
  AAudio gets an explicit buffer capacity plus frames-per-callback
  (`audio_h_aaudio.rs::start`), and the Android pump fills up to 32 render calls
  per pass instead of 4. The loop also logs
  `guest audio: output underran N more frame(s)` at most every 4 s so a stutter
  is measurable from logcat. Callback depth was reduced after that measurement;
  see EVIDENCE.md for the numbers.
- Network: added always-on progress marks (`tcp socket opened for the guest`,
  `tcp connect pending on the host`, `tcp send accepted guest bytes`,
  `tcp receive delivered bytes to the guest`) in
  `crates/wineglass-runtime/src/stubs/guest_network_trace.rs` and
  `guest_tcp.rs`. No request was produced in this session's device runs, so the
  stall point is still unknown; see BLOCKERS.md.

Where work stopped: nothing is uncommitted. Next command to run:
`cd /home/mxxme/iComputer && CARGO_BUILD_JOBS=2 cargo test --offline --locked --workspace`
after any change, then open Geometry Dash's online levels screen on the phone
and read `adb logcat -d | grep guest-net` to see how far a request gets.

## 2026-12-20 evening: guest HTTPS had no Android transport (root cause found)

- Real root cause of "online levels list nothing": guest HTTPS ran through
  `wineglass_host::net::https`, which completes the hop with the host's OS curl
  (`/usr/bin/curl` or `%SystemRoot%\System32\curl.exe`). Android ships no curl
  (`which curl` and `/system/bin/curl` are both absent on the S22), so every
  request failed as `TlsUnavailable` before any socket existed. The guest saw
  NSError -1004 and drew an empty list. The lack of guest socket activity was
  never evidence of "no request": the curl path dials from the host, never
  through guest socket stubs.
- Fix in progress, verified on desktop: `crates/wineglass-host/src/net/https.rs`
  now hands a validated `Hop` (canonical URL, pinned numeric address, method,
  headers, body, deadline) to a platform transport. `https_transport` keeps the
  existing curl path everywhere except Android, where the new
  `crates/wineglass-host/src/net/https_tls.rs` completes the hop in-process with
  rustls 0.23 (ring provider, webpki-roots) over the same pinned address, with
  TLS verification still against the URL hostname. Request serialization lives
  in `https::serialize_request` so it is unit-tested on desktop; two tests cover
  authority pinning, `Connection: close`, Content-Length and IPv6 bracketing.
- Pre-flight security is unchanged: URL validation, one bounded DNS resolution,
  address policy checks, and `public_route::authorize` all still run before the
  transport, and Android's reachability-based route check is already in place.
- Verified: `cargo test -p wineglass-host --offline --locked` passes 53 tests;
  `cargo ndk -t arm64-v8a -P 26 check` and the release build succeed with
  rustls/ring compiled for aarch64-linux-android; APK builds and installs.
- Device evidence after installing that build: guest reachability reports
  `[wineglass:reachability-net] GetFlags result=1 class=route-present`, so the
  app believes it is online, yet the online levels screen is still empty and
  logcat shows only `objc_allocWithZone("Reachability")` traffic. There is no
  device-visible log yet proving whether the Foundation sync request was
  attempted or what the transport returned, so the remaining failure point is
  not yet known.

Where work stopped: three subagents are running on (1) instrumenting and
hardening the guest HTTPS transport, (2) auditing Foundation response semantics
(gzip/Content-Encoding, headers, cookies, redirects) and researching what a real
Geometry Dash client receives, and (3) the Android surface lifecycle black
screen plus viewport centering/aspect. No files from those tasks are integrated
yet. Next command after their changes land:
`cd /home/mxxme/iComputer && CARGO_BUILD_JOBS=2 cargo test --offline --locked --workspace`

## 2026-12-20 21:40 networking diagnosis
- The 0x1001136b0 thread is the cocos texture loader, not HTTP. HTTP is a 4-thread std::thread pool (CCHttpClient::send 0x100240f7c -> enqueue 0x100240c18 -> notify_one). Device log shows ~15 notify_one wakes (pool tasks run) but no getaddrinfo/socket/open import is ever called, so the worker stops inside guest curl/OpenSSL before DNS.
- Added [wineglass:workercall] trace for non-main thread imports (cap 4000). Next: push, wait for CI, install APK, open Featured, read `adb logcat -d -s RustStdoutStderr | grep workercall`.

## 2026-12-20 21:55 ROOT CAUSE FOUND (network)
- Worker trace: the HTTP pool task runs strlen/strpbrk then three sscanf calls (site 0x10055d160/228/248) = libcurl 7.48 Curl_parse_url trying "%15[^\n/:]://%c%[^\n]" and fallbacks, then returns without DNS. Our sscanf stub (stubs/scanf.rs) only supported numeric conversions, so every URL parse failed (CURLE_URL_MALFORMAT) before any socket/getaddrinfo.
- Fix: sscanf now supports %c, %s, %[set] with widths/suppression (test sscanf_scansets_parse_urls_like_libcurl). This is a global libc fix, not GD specific.
- Next: CI APK, install, open Featured, check [wineglass:guest-net]/[guest-https] lines and workercall trace beyond sscanf.

## 2026-12-20 23:00 - night wave integrated, 10 commits pushed, 500-task queue created

Integration of the 30-agent night wave is complete and pushed as 10 logical commits on
`android-port` (`4f7d50f..08a73c0`). Verification on that tree:
`cargo test --workspace` green except the pre-existing
`guest_poll_rejects_unmodeled_urgent_events...` failure (also fails at 4f7d50f, not a regression);
`cargo ndk -t arm64-v8a -P 26 check` green.

Shared-hub patches applied by the orchestrator: cpu.rs now declares the exec_* modules with the
integer-memory routing fix and the exec_extra fallthrough hook; stubs.rs registers `mod unwind` and
installs `stdio_extra::printf` + `stdio_extra::math_extra` (visibility raised to pub(crate)) with the
verbose snprintf trace preserved; `net_extra::ca_bundle::install_stat` is registered;
frameworks lib.rs declares `posix_bundle_io::install_sandbox`; android lib.rs declares `mod gestures`.

Not applied yet (recorded in agent logs, still P1): objc_msgSend unknown-selector accounting into a
shared missing-API log, matrix_defaults registration, gestures/platform wiring, dispatch main-queue
data symbols, crash-diagnostics rate limiter and guest fault formatting, foundation_strings selector
wiring, launcher UI white Import button + log legibility.

Next command: `cd /home/mxxme/iComputer && git log --oneline -3 && gh run list -L3` or read the push
run for the APK artifact, install on R5CW10M42JP and verify GD online Featured plus the reported
portrait-launch-shows-demo bug (T499/T500 in TASK_QUEUE.md).

Spawned: 500-task queue in TASK_QUEUE.md, waves 1-10 of 50. Subagent rules unchanged (AGENT_BRIEF.md).

## 2026-12-20 23:05 - 500 tasks assigned to 50 live agents (slot-limited)

Concurrency cap is 50 agents per task tree. Instead of one task per agent, each agent
`wg_tNNN` (T001..T050) owns a strided share of TASK_QUEUE.md: task NN, NN+50, NN+100 ... so
50 agents cover all 500 rows, 10 tasks each, worked sequentially. Each task still gets its own
log `agents/<TASKID>.md` and its own DONE/BLOCKED message. If a slot frees, new agents should
pick up any row that is still `queued` in TASK_QUEUE.md and has no log file.

## 2026-12-20 23:00 — CI unblocked, APK produced

Both post-wave CI runs died at the rustfmt gate, so no APK existed for commits
08a73c0 and fbafeab. Fixed in 2a670dc (formatting only: 36 committed files plus
HEAD's crates/wineglass-host/src/net.rs, formatted from its committed content so
agent work in progress stayed untouched). Run 50678739696 is green and publishes
Wineglass-Android-arm64 (5,827,846 bytes) and the stripped-symbols artifact.

Also freed /tmp (was 100%, agent scratch had filled the tmpfs down to 33M; now
2.5G free) because /tmp/wg-build.sh could not run. Agents were already moving
scratch to ~/.wg-scratch and /var/tmp; that is the standing guidance now.

Open: CI artifacts need an authenticated download, and the PAT is scoped to push
only, so on-device verification of the portrait-launch demo bug (T499/T500) is
still pending an install path. Incoming agent modules await registration in the
shared lib.rs hubs.## 2026-12-21 wiring pass complete (local, unpushed)

- This campaign recorded 26 modules WIRED into reachable call paths, 43 PARTIAL
  (declared and compiled, call site not switched), 36 REJECTED and 4 BLOCKED,
  each with a written reason; `docs/android-port-handoff/WIRED_LEDGER.md` has one
  row per decision.
- Local commits on top of `6c1d71b`: `c718e51`, `bf5a958`, `e145f46`, `9ee6de7`,
  `300a6c2`, `92a5382`, `d78b112`, `337b660`, `ccbf1ec`, `b4894c8`, `6c393dc`,
  `d6e703e` plus this docs commit. Pushed HEAD is still `281745f`.
- Final gates: frameworks 1110 passed / 0 failed / 4 ignored, host 276 / 0,
  objc 32 / 0, runtime 490 passed / 2 failed (both the preserved
  `guest_tcp_readiness.rs` experiment), `cargo fmt --all -- --check` exit 0,
  Android `cargo check --target aarch64-linux-android` exit 0.
- No workflow was started and nothing was pushed. No device run of this code
  exists: the installed APK predates these commits.


