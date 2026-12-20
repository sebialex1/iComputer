# jit_spike (#8): JIT feasibility on Android

## Scope
Desk research only: can Wineglass add a JIT on Android (arm64 guest on arm64 host), and what must the interpreter keep. No code wired; no device test run (no experiment written, phone lock not taken).

## Files changed
- This log only.

## Commands run
- Read AGENT_BRIEF.md, DECISIONS.md, SUBAGENTS.md; listed crates/wineglass-runtime/src/cpu (about 6.9k lines of interpreter helpers); web searches below.

## Findings (web evidence, not measured by me)
1. Execute from app data is closed for targetSdk>=29: execve of files in the app home is denied, and files opened via dlopen cannot be made PROT_EXEC through a writable fd. https://developer.android.com/about/versions/10/behavior-changes-10
2. This blocks execve, not mmap(PROT_EXEC). untrusted_app keeps process execmem (the ART JIT needs it), and file execute (mmap PROT_EXEC, dlopen) is allowed; execute_no_trans and execmod are not. https://github.com/harshdhamaniya/android-security-handbook/blob/main/22-SELinux/mindmap.md and https://android.googlesource.com/platform/system/sepolicy/+/refs/tags/android-10.0.0_r31/private/untrusted_app_27.te (execute_no_trans only for targetSdk<=28)
3. Third-party on-device probes, untrusted_app, targetSdk 36 (Y700 tablet): anonymous RW->RX, RWX, and a memfd mapped RW and RX at once all work. https://github.com/zFitness/nx2arm/blob/arm-quick/RESEARCH.md
4. Android 16 (SM-X236N): mprotect of an anonymous page to RX and calling it works; execveat on a memfd is denied (EACCES). https://github.com/Meapri/android-on-linux/blob/main/docs/architecture/execution-backend.md
5. Other facts from the same probes (nx2arm): x18 is preserved by the kernel; tpidr_el0 is bionic's TLS; cntpct_el0 reads SIGILL, cntvct_el0 works; 39-bit user VA. AOSP also marks system AArch64 code execute-only, so never read other libraries' code. https://source.android.com/docs/security/enhancements
6. Correction to DECISIONS.md: "no JIT mapping is writable-executable" is too strong. The W^X rule is about files and execve. Anonymous executable memory is permitted for apps today. The decision to keep the interpreter still stands for other reasons (below), but its stated reason should be reworded.

## Caveats
- All device evidence is from other people's probes, on other devices. The S22 (R5CW10M42JP) is unmeasured. Vendor kernels or future Android could tighten this (Google has restricted execmem for some domains; apps have not been affected so far). Treat it as allowed but unguaranteed.
- Guest ARM64 on ARM64 host means no instruction translation, but it is not "run natively": guest memory accesses must be bounds-checked or relocated into the guest address space, syscalls and stubs must trap, system registers (TLS, cntpct) must be rewritten, and the guest's own pages cannot simply be mapped RX because of coherency and the interpreter's semantics. A rewriter (like nx2arm's) is the realistic shape.
- Needs icache maintenance (__builtin___clear_cache) after writing code; ART-style double mapping (memfd RW view + RX view) avoids ever having RWX and is reported to work.

## Recommendation: NO-GO for now (keep interpreter), conditional GO for a later spike
Reasons: (a) permission is likely available but unproven on our device; (b) the cost is a full block translator/rewriter plus precise-fault, self-modifying-code and signal handling; (c) the interpreter's shared semantics with desktop is the main test asset; (d) no measurement shows the interpreter is the bottleneck versus graphics/present. Revisit only if profiling shows CPU-bound guest execution.

## Design sketch (if revisited)
- Phase 0 (probe, about 50 lines, in jit_spike/, unwired): mmap anon RW, write `mov w0,#42; ret`, mprotect RX, clear_cache, call; also memfd dual-map; log result via RustStdoutStderr on the S22 under flock /tmp/wg-phone.lock. Gate everything on that probe at runtime, no device checks by app name.
- Phase 1: per-basic-block rewriter arm64->arm64 with a code cache (anon memfd, RW/RX dual map, W^X never simultaneous), block lookup by guest PC hashmap, direct block chaining later.
- Rewrites: loads/stores via guest base register + bounds (or reserved VA window), svc/stub calls -> exit to host, mrs tpidr/cntpct -> slot reads, sp alignment, exclusives and atomics fall back to interpreter, branches exit to dispatcher.
- Invalidate cache on guest writes to executable pages and mprotect changes.

## What the interpreter must keep
- It remains the reference and the fallback: any unimplemented/undecodable instruction, exclusive monitors, SIMD forms not yet translated, self-modifying code, JIT disabled by probe failure or setting, debugging/tracing, and precise exception state. Register state layout must be shared so execution can switch between interpreter and JIT at any block boundary. Desktop must keep running the interpreter-only path for test parity.

## Measured evidence
None (research only).

## Blockers
- No on-device measurement; needs a CI APK to run a probe.

## Requested integration
- Optional: reword DECISIONS.md "Keep the interpreter" reason per finding 6. No module registration needed (no code added).

## Exact next step
Orchestrator decides if a 50-line execmem probe in jit_spike/ is wanted; if so I add it and run it after the next CI APK.
