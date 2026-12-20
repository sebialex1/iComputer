# Next orchestrator: read this first

Updated after integration on 2026-12-20. The earlier historical handoff in
git carries an optimistic pre-integration reading of standalone reports.

## Verified stop point

Branch `android-port`. Actual code is committed through
`13c32d304c85af582695b7d82afe336a0cd5bfd9` and was verified on
`origin/android-port` at that SHA. A later docs-only commit records review.

Seven logical commits were pushed:

* `040c241` Host: bound and decode mediated HTTP responses.
* `dc48918` Foundation: dispatch NSRecursiveLock messages.
* `266215d` Foundation: track NSLock messages and unsupported contention.
* `ae1ebcb` Foundation: connect persisted NSUserDefaults dispatch.
* `bf5a7c9` Foundation: connect NSURLRequest copy semantics.
* `3190077` Foundation: preserve NSNull singleton identity.
* `13c32d3` Foundation: connect per-session NSCache state.

Ten source modules have a real production path with crate tests. Four are
host transport (IPv6 URL/authority, bounded body, chunked and gzip/deflate).
Six are Foundation classes (UserDefaults, NSLock, NSRecursiveLock, NSNull,
NSCache, NSURLRequest copy). NSLock/NSRecursiveLock have explicit unsupported
wait semantics; the others cover only their logged selector subsets.

## Do not claim more than the verified checks

* The necessary crate-visible re-exports, `super::*` imports, missing Clone
  types, `StubArgs` imports and floating-point ABI conversion were corrected
  one module at a time. Add no large batch of module declarations blindly.
* 88 host network-related tests and eight existing foundation HTTP tests pass.
* NSRecursiveLock 9, NSLock 8, UserDefaults 12, URLRequest 6, NSNull 8 and
  NSCache 15 focused tests pass.
* `cargo fmt --all -- --check` passes on the current committed source.
* `cargo ndk -t arm64-v8a -P 26 check --locked` passes for that source.
* `cargo test --workspace` is NOT green: the pre-existing readiness test fails
  baseline trees, and experimental local changes reproduced other contract
  failures. The local experimental edit is not part of the commits above.

Run `git status --short`, `git diff -- crates/wineglass-runtime/src/stubs/guest_tcp_readiness.rs`,
`git log --oneline -10`, and `git ls-remote origin refs/heads/android-port`
before touching anything. Local checkout is source of truth; never pull/reset
or overwrite the experimental poll edit or remaining untracked agent modules.

## Exact pending blockers

### Workspace/general test

General CI remains red at `guest_poll_rejects_unmodeled_urgent_events_and_never_fakes_wait_timeouts`.
The select/poll fixture contracts, prior-invalid FD and terminal bits,
priority/band and HTTP client masks must be audited together. The experimental
edit did not pass in a full suite and is not pushable. Treat it as in-progress
blocking evidence, not an accepted fix. See `BLOCKERS.md` and CI runs below.

### No APK install path yet; current device claims impossible

R5CW10M42JP (SM-S901B, Android 16) is attached, so previous "no target"
language is obsolete. But unauthenticated GitHub artifact-zip download gives
HTTP 401. The supplied push-only PAT must not be repurposed for this retrieval.
Obtain a separately authorized artifact download or supplied fresh APK; only
then install GD and verify Featured, home/resume viewport, settings and logs.
Do not validate the new code using the older installed APK.

## Report inventory and queue

Read `INTEGRATION_REVIEW_2026-12-20.md` first. There are 118 numbered T
reports plus one T452 device log = 119 entries. Ten reports produced integrated
modules. Six of those describe partial semantics, and as recorded in the
queue eleven rows are done (including reference verification), 103 partial,
six blocked, 380 queued. `partial` is not done.

The remaining Foundation entries are not guaranteed drop-ins even when reports
call them done. Many gate on host memory state, guest callbacks/scheduling,
clone behavior or per-object ownership. Most reports with no rejection have
standalone model evidence at best. Unchecked UI/GL syntax has been observed
broken (`gles/scissor_test.rs`,`px < self.y bool`), hence that batch must not
be declared in a group. There is no approved complex UI feature integration
from this pass. Most display/input/audio/device rows remain unwired.

Appearing under `docs/android-port-handoff/agents/*.md` doesn't give a report
working runtime claims. Do not treat a created `.rs` file as production code.

## CI/APK evidence

* `bf5a7c9` Android run 50681596079 — success.
* `13c32d3` Android run 50682242327 — success.
* `bf5a7c9` CI run 50681596047 — failure.
* `13c32d3` CI run 50682242312 — failure.
* Final review commit `ac7c784`: Android run 50683109484 — success; CI run
  50683109474 — failure. Its APK artifact is `17389501306`, 5,904,562 bytes.

Latest code-run Android APK artifact `Wineglass-Android-arm64` is 5,904,559
archived bytes, artifact ID `17389036226`. Symbols archive exists, 6,362,024
bytes. API-confirmed metadata is not device proof and not an actual installed
APK. APK size is different from the older 5,827,846 byte run because the
transport and Foundation modules are now integrated.

## Safe next integration

1. First audit the pre-existing readiness test and experimental diff. Work on
   a small fix or isolate what should not change about public behavior; rerun
   `cargo test --offline --locked --workspace`, never only one test function.
2. Restore the workspace general gate without fabricating terminal or
   priority events. Do not push a failed readiness edit.
3. For subsequent modules, verify their specific call set in server test and
   crate dispatch. Start with genuinely small Foundation class candidates or
   the timebase stub after reading actual glue signatures and state ownership.
4. Re-run module tests, then crate tests, Android check and `cargo fmt
   --all`, followed by `cargo fmt --all -- --check`, before pushing logical
   batches to `android-port` only. Never `main`.
5. Get a non-push artifact path and install the current CI APK. Record exact
   logs/screenshots for GD online Featured, home/resume, viewport and shell.
6. Keep `INTEGRATION_REVIEW_2026-12-20.md`, `STATUS.md`, `EVIDENCE.md`,
   `BLOCKERS.md` and `TASK_QUEUE.md` consistent with what actually passed.

## Scratch and authentication

Only orchestrator cargo gate, `/tmp/wg-build.sh`, with 2 jobs. Keep each
agent scratch and TMPDIR under `~/.wg-scratch/<agent>/`. Repository is not a
scratch dir. `~/.config/opencode/secrets/github_pat` is push-authentication
only. Do not print, log, commit, paste or use it to download artifacts.
