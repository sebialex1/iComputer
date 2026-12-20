# Next orchestrator: read this first

Written at the point the 50-agent wave was still running. The orchestrator could no
longer assume it would be around to verify, so this file records what is safe, what is
pending, and how to finish the integration without breaking the tree.

## State that is safe

- Branch `android-port`, HEAD `25d25de`, pushed. No divergence from the remote.
- CI run 50678739696 (commit `2a670dc`, docs-only change since) is green and publishes
  `Wineglass-Android-arm64` (5,827,846 bytes) plus `Wineglass-Android-arm64-symbols`.
  The rustfmt gate now passes; it failed on the two earlier runs and produced no APK.
- Working tree: 0 modified tracked files, 121 new untracked `.rs` modules and 124 agent
  logs under `docs/android-port-handoff/agents/`. Untracked files do not affect CI, so
  HEAD builds and ships exactly as verified.

## Do not repeat this mistake

An attempted first integration batch registered three agent modules in
`crates/wineglass-frameworks/src/lib.rs`:

- `mod foundation_nsrecursivelock;` with `reset()` and an instance hook,
- `mod foundation_nsuserdefaults;` with a `user_defaults` field, `register_class`,
  class and instance hooks,
- `mod foundation_nsurlrequest_mutable_copy;` with an `nsurlrequest_copy` field and an
  instance hook.

It produced 18 compile errors and was reverted (`git checkout --
crates/wineglass-frameworks/src/lib.rs`) so HEAD stays green. The failures are worth
knowing before you retry, because they are structural rather than cosmetic:

- `E0364`/`E0603`: the glue functions in `foundation_nsuserdefaults.rs` are declared
  `pub(super)` inside `mod guest` and then re-exported; the re-export does not raise
  visibility, so `lib.rs` cannot name `UserDefaultsStore`, `register_class`,
  `class_message` or `instance_message`. The module needs its public surface widened
  (`pub(crate)`) before registration.
- `E0432`: `foundation_nsurlrequest_mutable_copy.rs` imports `super::FrameworkState`,
  `super::GuestMemory` and `super::StubOutcome`, which do not exist under those paths
  once the module is a child of the crate root. Its `use super::*;` form is what other
  modules use.
- `E0277`: `FrameworkState` derives `Clone`, so every field type must be `Clone`:
  `Accounting` and `Store` need the derive.
- `E0609` errors in `foundation_nscondition.rs` were cascade noise from the failed field
  type above, not a real defect.

Lesson: register one module, compile, then register the next. A batch of three cost more
than three single integrations would have.

## Build gate policy

`/tmp/wg-build.sh` serialises cargo behind `/tmp/wg-build.lock` with 2 jobs. During the
wave 47 agents queued cargo jobs at once and the lock stopped moving for over 14
minutes, blocking integration. The queued runs were cancelled and the agents were told
that the gate is orchestrator-reserved: agents verify with standalone `rustc --test`,
harnesses with `#[path]` includes, and stub crate roots, and they record any cargo
command as the orchestrator's verification step instead of waiting on it. Enforce this
if you spawn another wave; it is the difference between a moving gate and a dead one.

## Scratch and disk

- `/tmp` is a 3.9 GB tmpfs and agents filled it to 100%, which breaks the build wrapper.
  It was cleared; agent scratch now belongs under `/home/mxxme/.wg-scratch/<agent>/`
  with `TMPDIR` pointed there. Top-level scratch directories in `/home/mxxme` were
  consolidated into that folder.
- The repository must not be used for scratch output.

## What the wave delivered

Almost every report is a new module with standalone evidence (exact hand-computed
vectors, published spec vectors such as GB/T 32907-2016 for SM4, differential tests
against independently written references, real loopback sockets for network code) and a
"Requested integration" section giving copy-pasteable patch snippets plus the verify
command. Several agents also found real defects in existing code rather than only adding
parallel models, for example:

- `net.rs` emits `Host: ::1:8080` for IPv6 URLs, losing the brackets required by RFC 7230.
- plain-HTTP `net.rs` reads responses with unbounded `read_to_end` and never checks
  `Content-Length`, so a truncated response can pass as complete.
- `stubs.rs` registers `getenv` as a handler that always returns NULL, and has no
  `setenv`/`unsetenv`/`putenv` at all.
- `dlopen(NULL)` and `dlerror` were both wrong: a documented success returned 0, and
  armed errors were never readable.
- `display_link.rs` hardcodes 60 Hz in six places, so a 120 Hz panel gets half the
  callbacks and a 16.667 ms duration.
- `UIScreen mainScreen` allocated a fresh object per call.

Those patches touch shared hubs, which agents must not edit. Apply them deliberately,
one per commit, with the crate test run for that area.

## Suggested order

1. Net and stubs fixes first: they are defect repairs in code that already runs, they
   carry the highest value per line, and each has a measured before/after.
2. Then Foundation modules, one registration per compile, widened to `pub(crate)` where
   the errors above appeared. Start with `foundation_nsrecursivelock`, which is the
   smallest hook and needs no field.
3. Then UI and GL modules, which mostly need a `mod` line plus a dispatch arm.
4. Leave device-dependent rows blocked until an APK can be installed. The artifact
   download needs authentication and the PAT at `~/.config/opencode/secrets/github_pat`
   is scoped to push only, so do not repurpose it; get an install path some other way.
5. After each batch: `cargo fmt --all -- --check` locally, because the CI format gate
   fails the whole run before any artifact is produced.

## Queue

`docs/android-port-handoff/TASK_QUEUE.md` holds the 500 rows; 50 agents were each given
ten strided rows, so coverage spans the whole file. Statuses are only as current as the
last update; trust the agent logs over the queue's Status column when they disagree.
