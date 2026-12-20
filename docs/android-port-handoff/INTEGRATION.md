# Integration runbook (next orchestrator)

You are resuming an integration wave. Do these in order, do not skip.

1. Orient: `cd /home/mxxme/iComputer && git status -sb && git log --oneline -12`
   Read STATUS.md (newest entry first), TASK_QUEUE.md, SUBAGENTS.md, BLOCKERS.md, and
   `ls docs/android-port-handoff/agents/`. If an agent log is missing, search
   `git diff`, `/tmp/swarm`, and recently modified files; mark it missing, never invent.
2. Triage agent logs: classify done / partial / blocked from the log's evidence, not its tone.
   Grep every `## Requested integration` section; those are the shared-hub edits only you can make
   (stubs.rs, frameworks lib.rs, Cargo files, workflows, cpu.rs module lists).
3. Apply shared patches one file at a time. After each hub file, `cargo check -p <crate>` so a
   broken patch is isolated. Shared hubs are orchestrator-only; agents must never touch them.
4. One locked verification gate (2 jobs, 8 GB machine):
   - `/tmp/wg-build.sh test --offline --locked --workspace`
   - `cd crates/wineglass-android && /tmp/wg-build.sh ndk -t arm64-v8a -P 26 check --locked`
   - `cargo fmt --check` on changed crates.
   Known pre-existing failure: `stubs::guest_tcp::readiness::tests::guest_poll_rejects_unmodeled_urgent_events_and_never_fakes_wait_timeouts`
   fails at 4f7d50f and later; it is not your regression. Everything else must be green.
5. Commit in logical units on `android-port` only, never main. Reference the agent task id in the
   body. Trailers: end commit messages with `Co-authored-by: Perplexity <noreply@perplexity.ai>`.
6. Push without exposing the token:
   `git -c credential.helper='!f() { echo username=x-access-token; echo "password=$(cat /home/mxxme/.config/opencode/secrets/github_pat)"; }; f' push origin android-port`
   Never print, log, commit or paste the PAT. If push is rejected, local wins: fetch, inspect, and
   integrate remote only where it does not destroy local history; report divergence in STATUS.md.
7. CI: watch the push run. Artifact `Wineglass-Android-arm64` (and `-symbols`). Record run id.
8. Device: SM-S901B `R5CW10M42JP`, arm64, adb attached.
   `adb install -r <apk>` (uninstall only if the signature changed), then verify GD online Featured,
   home/resume, viewport centring, launcher/settings/log screenshots, and the portrait launch bug
   (T499/T500). Wrap phone work in `flock /tmp/wg-phone.lock`. Only one agent drives the phone.
9. Update STATUS.md (exact stop point + next command), EVIDENCE.md (measured numbers only),
   BLOCKERS.md, TASK_QUEUE.md statuses, SUBAGENTS.md wave table.
10. Spawn the next wave from TASK_QUEUE.md (filter `Status=queued`, group by Wave column), then
    repeat this runbook.

Session-death safety: everything above is on disk. If you die mid-step, the next orchestrator reads
STATUS.md and continues from the exact command recorded there.
