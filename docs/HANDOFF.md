# Wineglass / iComputer continuation

## Start here

Use the newest pushed main at https://github.com/sebialex1/iComputer. The runtime checkpoint for this document is c565c5c. History includes phase4-phase5-local and windows-cross-platform. Those branches were consolidated into main by request. Preserve a single updated remote main unless the owner asks otherwise. Fetch and inspect branch, status, recent commits, README, docs/ROADMAP.md, docs/REUSE.md and the latest CI before changing code. Preserve any newer work.

The owner's immediate goal is the **actual supplied Geometry Dash 2.208 IPA** running interactively in the native window. It is the priority because the owner can verify it directly. Build reusable compatibility for other apps at each step. The longer-term goal is broad iOS API and instruction coverage, including rendering, input, audio, storage and networking. Keep implementation generic. Never replace the guest with a demo, hardcoded frame, reconstructed game or host-side imitation. Never skip assertions or patch the app to pass a blocker.

## Exact stopping point

* Windows, unsigned calculator baseline verified. Geometry Dash is **not rendered or playable**. Its supplied arm64 iPhoneOS executable reports cryptid 0. No extraction to the repository is needed. Keep the IPA, game data and raw logs local.
* The last two headless launches both stopped at instruction **0x0ea0e822 at 0x100022ba0** after **13,544,336 steps**. The error footer reports 0x100022ba4 because the interpreter advances PC before dispatch. The libc++ substring constructor edit completed and this is the next failure.
* First action: reproduce, confirm the instruction encoding with an AArch64 disassembler, write a focused regression in crates/wineglass-runtime/src/cpu.rs, implement its full lane and flag semantics and rerun. Check SIMD compare-with-zero forms. Do not special-case the address. Track the first actual fault in each log. The unresolved import list includes metadata and uncalled symbols.
* Evidence so far: 6,196 resources indexed, 359 static initializers, AppController launch callback, EAGLView and CCES2Renderer initialization, landscape and hidden status bar, first 429x147 optimized PNG decoded and uploaded to texture 3, 2D shader inputs recorded, launch sheet binary plist loaded. No guest presentation observed. A texture upload alone does not establish a rendered frame.

## Parallel work requested by the owner

Spawn many independent subagents using the strongest model and highest reasoning effort available and allowed by the session. Use available concurrency efficiently, with staggered waves for additional tasks. Give each agent a distinct file scope. Keep one integration owner for shared files and the real IPA test. Do not let agents run simultaneous visible windows, modify one another's files, publish data, push branches or race on a shared build directory. Use separate worktrees or target directories if necessary. Keep memory use reasonable on 8 GB hosts.

1. CPU owner: reproduce the exact blocker, add instruction-family decoding and tests for 64/128-bit widths, signs, NaNs, zeroing and aliasing. Build a reusable instruction coverage map and profile hot blocks. Avoid one-off PC checks.
2. Graphics owner: finish GLES vertex and index input, shader translation, textures, viewport, blending and frame presentation. Own gles.rs and gles/pipeline.rs. Test using small deterministic input buffers.
3. Window and input owner: native Vulkan lifecycle, frame delivery, display link callbacks, landscape, touch begin/move/end and keyboard. Coordinate interfaces with the graphics owner. Own wineglass-graphics and the CLI event loop.
4. Resource owner: test bitmap decoding, CG pixel formats, plist dictionaries, bundle paths and container storage. Replace unsupported fallbacks with precise diagnostics. Own bitmap.rs, streams.rs and bundle.rs.
5. Subsequent waves: guest ABI and thread scheduling, audio, networking, package validation and sandbox hardening, Linux/Windows performance and CI. Integrate small commits and confirm each on the guest.

## Reproduce from a Windows checkout

Use PowerShell. Set the environment variable below to the owner-supplied local file. The local handoff copy includes the path. Do not fetch a replacement.

```powershell
git fetch origin --prune
git status -sb
git log -10 --oneline
cargo build --locked -p wineglass-cli --bins
$env:WINEGLASS_MESSAGES = '1'
& .\target\debug\wineglass.exe run $env:WINEGLASS_IPA --headless
$logs = Join-Path $env:LOCALAPPDATA 'Wineglass\Wineglass\data\logs'
$log = Get-ChildItem $logs -Filter '*.log' | Sort-Object LastWriteTime -Descending | Select-Object -First 1
Select-String -LiteralPath $log.FullName -Pattern 'launch blocker|\[screen\]|\[gles\]|\[wineglass:image\]|\[bundle\] plist|Worker exit'
```

On Linux the usual log directory is ~/.local/share/wineglass/logs or $XDG_DATA_HOME/wineglass/logs. Per-app containers are siblings of logs. WINEGLASS_TRACE logs every instruction and can produce huge files. Prefer targeted bounded traces. Logs can contain guest strings, user input and private paths. Review before sharing. Only use trusted authorized unencrypted files. No DRM bypass, no decrypted App Store builds, no Apple firmware, SDK, private headers, SF Symbols or other Apple assets. Treat the runtime as experimental and unsuitable for untrusted code.

The owner wants to see **real visual progress**. Continue headless while blocked before rendering. As soon as a real guest frame can be shown, run the launcher visibly and leave the window available to the owner. Capture proof of the actual app, including a landscape frame and interactive input. On Windows use the GUI executable directly.

```powershell
& .\target\debug\icomputer.exe $env:WINEGLASS_IPA
```

Opening icomputer without arguments opens the picker. Windows supports dropping an IPA onto the executable. CLI accepts wineglass run App.ipa or App.app. F2 toggles debug UI. F3 requests rotation for live UIKit scenes. Verify rotation and guest layout in practice. The user wants file logging and no debug chrome by default.

## Implementation map and known gaps

* wineglass-cli/src/bundle.rs reads IPA ZIP or .app, parses binary/XML plist and validates main and embedded images. Current in-memory limit 512 MiB. Embedded dependencies are recognized but linking is incomplete. Some resource warnings predate the partial PNG decoder. Review warning accuracy.
* wineglass-cli/src/launcher.rs starts the same executable as a worker and redirects diagnostics to disk. main.rs loads the guest, indexes classes, runs initializers, runs main, then starts the shell. Currently the shell waits for main to return. For live games, publish frames while the guest runs and let the main thread drive winit. Do not wait for an entire guest loop to exit before showing the window.
* wineglass-loader handles local definitions, import slots and S_MOD_INIT_FUNC_POINTERS. wineglass-runtime/src/cpu.rs handles ARM64 and callback execution. memory.rs caches instruction pages with write invalidation. Before/after debug timings on the same 13,292,837-step checkpoint were 13.7s and 5.5s, including compiler optimization. This is a startup observation, not a gameplay FPS measurement. Profiling, block decoding and comprehensive instruction mapping remain open.
* Frameworks lib.rs models UIKit, Objective-C, Swift, EAGL and shared state. Resource stdio is read-only. Foundation file mapping is partial. Audio reports no available AudioUnit device. Mutex handling assumes one guest thread. Full ARC, C++ teardown, asynchronous callbacks, guest scheduling, preferences and filesystem isolation need work.
* gles.rs tracks objects and texture uploads. gles/pipeline.rs records shader sources, attribute bindings and uniforms. Its current compile/link checks are approximate. **No complete GLSL compiler, draw submission or game frame loop exists yet.** Implement glVertexAttribPointer and buffer ownership, glDrawArrays/glDrawElements, transformations and textured triangle batches, with bounds checks. Validate supported shader semantics. Surface, Draw and Vertex in wineglass-graphics/src/scene.rs and the egui mesh path in shell.rs provide a destination. EAGL presentRenderbuffer swaps staged batches to the front. Verify actual draw data, viewport, projection, alpha and orientation. Test each stage, including offscreen pixel checks and native window proof.
* Linux first and Windows second. Rust, winit and wgpu with common Vulkan 1.3 features. Default phone surface 390x844 points, landscape 844x390, resizable with aspect preserved. Follow README and REUSE. Keep platform-specific code behind small abstractions. Target i3-8100, RTX 2060 6 GB, 8 GB RAM, AVX2 baseline. No AVX-512 requirement. No VM, QEMU or vphone clone.
* Phase 5 networking remains unverified. Cover real guest NSURLSession GET/POST, redirects, TLS verification, async completion and NSError, basic BSD sockets and host link status. Keep private, loopback and link-local blocked unless explicitly enabled for development. Test a deterministic local server and a public HTTPS endpoint.

## Regression and delivery

The separate external StandardCalculator test uses the real arm64 iPhoneOS Release executable from Actions fixture run 50410692213. On Windows the guest showed 7+8, 15 and clear to 0 in a native Vulkan window. Its packaged IPA worked. Keep it as a regression, not the current development target. The regular suite ignores that external fixture test. Linux interactive proof and the supplied game's first presented frame are still open.

```powershell
cargo test -p wineglass-runtime -p wineglass-frameworks
cargo test -p wineglass-tests --test standard_calculator -- --ignored
cargo fmt --all -- --check
cargo test --workspace --locked
git diff --check
git status -sb
gh run list --branch main --limit 3
```

Set STANDARD_CALCULATOR to the external executable before running its test. The checkpoint passed formatting, 52 workspace tests and the separate external test on Windows. Verify the newest CI run by SHA and check both downloadable Windows and Linux packages. Do not commit target, logs, binaries, IPAs, .app bundles or secrets. Report the exact first blocker, test results, visual evidence, branch, commits and remaining gaps. Never label an app functional based on process exit alone.
