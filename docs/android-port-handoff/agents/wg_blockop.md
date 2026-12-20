# wg_blockop — NSBlockOperation execution + NSOperationQueue real drain

## Scope

Wire two existing Foundation modules into real call paths:

1. `NSBlockOperation` — `-start`/`-main` must invoke the stored blocks through the
   guest block `invoke` pointer, keep the documented state machine (executing →
   finished, `completionBlock` after the body, cancel honoured).
2. `NSOperationQueue` — replace the "retire unexecuted" stub with real execution:
   `-addOperation:` enqueues and runs, honouring suspension, the concurrency
   limit, `cancelAllOperations`, and `waitUntilAllOperationsAreFinished` without
   hanging the guest.

## Files changed

- `crates/wineglass-frameworks/src/foundation_nsblockoperation.rs`
- `crates/wineglass-frameworks/src/foundation_nsoperationqueue.rs`
- `docs/android-port-handoff/agents/wg_blockop.md` (this log)
- `docs/android-port-handoff/WIRED_LEDGER.md` (one appended row per module)

No other file was left modified. `crates/wineglass-frameworks/src/lib.rs` was
touched only transiently to compile-test the hook and was reverted byte-for-byte
to its state before my edit (`grep run_plan crates/wineglass-frameworks/src/lib.rs`
is empty); the final hook is under **Requested integration** below.

## What the code now does

### NSBlockOperation

- `Registry::start_items(id)` runs the existing `BlockOperation::start` state
  machine and collects every block the documented checks allow, in order:
  execution blocks first, then a due `completionBlock`. A blocked
  (`isReady == false`) or already-finished operation yields nothing; a cancelled
  operation yields only its completion block; an operation cancelled outside a
  queue delivers its completion block exactly once.
- Dispatch: `-start` and `-main` now return
  `Reply::Start(StartPlan { items })` instead of a bare receiver id, so the
  adapter receives the ordered block list. `-main` shares the `-start` path
  (documented in the module header as a deviation: a directly-sent `-main` also
  delivers a due completion block).
- `run_plan(plan, mem)` (adapter side) resolves each block id to the `invoke`
  field at `block + 24` — the same `Block_layout` offset the `UIAction` handler
  and the `AVAudioSession` permission path already use — and emits a
  `StubOutcome::GuestCallback` chain that calls each block as `void (^)(void)`,
  chaining on resume. A block whose header or `invoke` is unreadable is reported
  (`[wineglass:foundation-nsblockoperation] ...`) and skipped rather than called
  at a made-up address. `-start` returns void, so the chain ends in `Return(0)`.

Honest limitation: a stub cannot resume native code after its last guest call, so
the state machine reaches `finished` when the chain is *planned*, not when the
last block returns. A block that re-enters `-isFinished` on its own operation sees
`YES`; any observation after `-start` returns to the guest is correct.

### NSOperationQueue

- Removed `drain_unexecutable` (retired work unexecuted). `drain(g, queue,
  selector, a, mem)` now: asks `Queue::next_startable` which operations may start
  (that function already encodes suspension, `maxConcurrentOperationCount` and
  cancellation retirement), builds one guest call per operation body, and drives
  them as a `GuestCallback` chain. On the final resume the started operations are
  finished in the queue, so `operationCount` really drops when the bodies return.
- Per operation: an `NSBlockOperation` this layer created runs its execution
  blocks (and any due completion block) through `start_items` + the block
  `invoke` pointer — i.e. what its `-start` does. Any other operation is started
  by calling its own guest `-start` IMP (`ObjcRuntime::lookup_guest_imp`), so a
  guest `NSOperation` subclass runs its real body.
- Triggers: `-addOperation:`, `-addOperations:waitUntilFinished:`, and
  `-setSuspended:NO`. `-setSuspended:YES` runs nothing. An operation with no
  runnable body (unknown class with no guest `-start`, block header unreadable)
  is recorded in the ranked missing-API log as `operation-execution` and retired,
  preserving the previous no-hang guarantee.
- Drain model (documented at the top of the file): the guest has one cooperative
  thread, so the drain is synchronous inside the message that made work runnable.
  No thread or tick pump is invented.
- `-waitUntilAllOperationsAreFinished` still never blocks: after a synchronous
  drain there is nothing left to wait for, and it logs only when work remains
  queued (suspended or unrunnable).

## Commands run and test output

All cargo through the shared gate, targeted filter, offline/locked:

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_blockop \
  /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked nsblockoperation -- --nocapture
```

```
test result: ok. 23 passed; 0 failed; 0 ignored; 0 measured; 791 filtered out
```

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_blockop \
  /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked nsoperationqueue -- --nocapture
```

```
test foundation_nsoperationqueue::execution_tests::adding_a_guest_operation_calls_its_start ... ok
test foundation_nsoperationqueue::execution_tests::adding_a_block_operation_invokes_its_block ... ok
test foundation_nsoperationqueue::execution_tests::a_suspended_queue_runs_nothing_and_resuming_drains ... ok
test foundation_nsoperationqueue::execution_tests::operation_without_a_runnable_body_is_reported_and_retired ... ok
test result: ok. 17 passed; 0 failed; 0 ignored; 0 measured; 797 filtered out
```

Both runs were made with the hook in **Requested integration** applied to
`lib.rs` (the block-op `Reply::Start` arm) and with the queue call site already
passing `mem`. That edit was reverted afterwards; see Blockers.

New tests proving the wiring:

- `foundation_nsblockoperation::invocation_tests::start_plan_becomes_a_guest_call_chain`
  — a mapped block header makes `run_plan` emit `StubOutcome::GuestCallback`.
- `...::unreadable_block_is_skipped_and_start_returns_void` and `empty_plan_calls_nothing`
  — no fabricated call.
- `...::cancelled_operation_reports_only_its_completion_block` — cancel honours the
  documented `-start` exit while still delivering `completionBlock`.
- `foundation_nsblockoperation::tests::instance_dispatch_covers_the_state_surface`
  — `-start` now reports `StartPlan { items: [11, 12, 77] }` (blocks then
  completion) and the operation is finished afterwards.
- `foundation_nsoperationqueue::execution_tests::adding_a_guest_operation_calls_its_start`
  — a queued foreign operation is started by calling its guest `-start` IMP.
- `...::adding_a_block_operation_invokes_its_block` — a queued `NSBlockOperation`
  produces a guest callback for its block and reaches finished.
- `...::a_suspended_queue_runs_nothing_and_resuming_drains` — suspension blocks the
  start, `operationCount` stays 1, `-setSuspended:NO` drains it.
- `...::operation_without_a_runnable_body_is_reported_and_retired` — reported and
  retired, count 0, no hang.

## Real call path now reached

With the hook applied: guest `-[NSBlockOperation start]` → shared `objc_msgSend`
dispatch → `foundation_nsblockoperation::instance_message` → `Registry::start_items`
(state machine) → `Reply::Start(StartPlan)` → `run_plan` → block `invoke` read from
guest memory → `StubOutcome::GuestCallback` → guest block body runs.

Guest `-[NSOperationQueue addOperation:]` → `foundation_nsoperationqueue::instance_message`
→ `Queue::add` + `next_startable` → per-operation frame (block `invoke` or guest
`-start` IMP) → `Drain::drive` → guest bodies run → resume finishes the queue
operations.

## Blockers

1. `NSBlockOperation` execution is not reachable in the committed tree yet: the
   `Reply::Start` arm in `lib.rs` still returns 0, so `run_plan` is never called.
   The module code and its tests are complete; the one hook below is required.
   Until then this module is PARTIAL, not WIRED.
2. `NSOperationQueue` needs `mem` at its `lib.rs` call site. A concurrent hub edit
   in the working tree already passes `mem` (line ~2514,
   `&mut g, receiver, &sel_name, a, mem,`); if that edit is kept, no action is
   needed. My queue module's signature requires it.
3. During verification the shared tree was red from another agent's in-progress
   edit (`foundation_nsdateformatter.rs`: `no field date_formatters on
   FrameworkState`), not from these two files. After the freeze I stopped cargo
   per instruction; the test counts above are from the last coherent tree state
   where both filters ran green.
4. Execution was desktop-tested only (crate tests). Nothing was measured on
   device; the installed APK is an older CI build, so no device claim is made.
5. Documented deviation: operation state reaches `finished` when the guest-call
   chain is planned, because a stub cannot resume after its last guest call.
6. `cancelAllOperations` retires cancelled pending operations in the queue model
   (pre-existing, unit-tested behaviour), so a cancelled operation's
   `completionBlock` is not delivered on that path. Block-level `-cancel` does
   deliver it, as the new test shows.

## Requested integration (exact patch, `crates/wineglass-frameworks/src/lib.rs`)

Required. In the instance-side `NSBlockOperation` dispatch block (the arm that
currently reads `Reply::Missing | Reply::Start(_)` and returns 0, around line
2725), replace:

```rust
                        foundation_nsblockoperation::Reply::Missing
                        | foundation_nsblockoperation::Reply::Start(_) => {
                            return StubOutcome::Return(0)
                        }
```

with:

```rust
                        foundation_nsblockoperation::Reply::Start(plan) => {
                            return foundation_nsblockoperation::run_plan(plan, mem)
                        }
                        foundation_nsblockoperation::Reply::Missing => {
                            return StubOutcome::Return(0)
                        }
```

`mem` is already in scope at that point (the neighbouring `foundation_nstimer`
call passes it), and the surrounding `FrameworkState` destructuring borrow is not
affected because `run_plan` takes the owned plan plus `mem` only.

Also required unless already present (it is in the current working tree, added by
a concurrent hub edit):

```rust
                if let Some(result) = foundation_nsoperationqueue::instance_message(
-                    &mut g, receiver, &sel_name, a,
+                    &mut g, receiver, &sel_name, a, mem,
                ) {
```

The class-side `NSBlockOperation` arm (`Reply::Start(_)` around line 2125) needs no
change: class messages never produce `Start`, and the pattern still compiles.

## Exact next step

Orchestrator: apply the `Reply::Start` arm patch above (and confirm the queue call
site passes `mem`), then run the two targeted filters
(`nsblockoperation`, `nsoperationqueue`) in one crate build; both should report
23 and 17 passing. After that, flip both WIRED_LEDGER rows from PARTIAL to WIRED.
