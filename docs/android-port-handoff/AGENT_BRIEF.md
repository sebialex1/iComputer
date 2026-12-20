# Subagent brief (shared rules)

Repo /home/mxxme/iComputer, branch android-port ONLY. (/home/mxxme/iComputer-eys is an empty dir; ignore it.)
Read first: docs/android-port-handoff/{README,STATUS,DECISIONS,BLOCKERS,EVIDENCE,SUBAGENTS}.md.

## Hard rules
- NEVER git commit, push, checkout, stash, reset or rebase. The orchestrator commits. Edit working tree only.
- NEVER read, print or reference ~/.config/opencode/secrets/*. No secrets/keys/IPAs/Apple files in docs or logs.
- Edit ONLY files you own (table in SUBAGENTS.md) plus your log docs/android-port-handoff/agents/<task_name>.md.
  Need a change elsewhere (e.g. registering a new stub module in stubs.rs or frameworks lib.rs)? Put the exact
  patch/snippet under "Requested integration" in your log; the orchestrator applies it. New files in your own new
  module are fine.
- 8GB RAM machine shared by 30 agents. Every cargo build/test/check MUST go through: /tmp/wg-build.sh <cargo args>
  (serialises with flock, 2 jobs). Never run cargo directly, never run release builds locally (CI does release).
  Prefer `cargo test -p <crate> --offline --locked <filter>` and `check` over full workspace runs.
  Android check: /tmp/wg-build.sh ndk -t arm64-v8a -P 26 check --locked   (run in crates/wineglass-android)
- Phone: adb device R5CW10M42JP (SM-S901B, arm64). Logs: adb logcat -d -s RustStdoutStderr. Do not uninstall the app
  or wipe data. Only one agent at a time may drive the phone: wrap with `flock /tmp/wg-phone.lock <cmd>`; keep holds short.
  The installed APK is old CI build; new code cannot be device-tested until the orchestrator pushes a CI APK, so
  state "compile-checked/desktop-tested only" honestly unless you measured on device.
- No per-app hacks (no checks on bundle id/app name). Universal behaviour with safe defaults. No Apple binaries/SDK/private headers/DRM bypass.
- UI work: minimal black/white Unslop; colour only from real app icons; white Import button; no fake stats, badges,
  counts, pills, blue accents, gradients, glow; no fake controls (omit and record blocker).
- Measured evidence only: numbers before/after, test output excerpts. No "feels faster". If you cannot measure, say so.
- Do not redo finished work: check git log / git diff first.

## Deliverable
Write docs/android-port-handoff/agents/<task_name>.md: Scope, Files changed, Commands run, Test output (short excerpt),
Measured evidence, Blockers, Requested integration, Exact next step. Then send a <=15 line summary to /root via message_agent
(start with "DONE" or "BLOCKED"). Budget: finish in a bounded effort; report partial honestly rather than looping.
