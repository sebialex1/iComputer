# wg_found — matrix_defaults wiring + NSOrderedSet decision

Status: PARTIAL (matrix_defaults: wire patch written and unit-tested, not applied, so not
crate-verified; foundation_nsorderedset: REJECTED with reason). Cargo frozen by orchestrator
mid-task, so no crate-level verification was run for the patch.

## Scope

1. `crates/wineglass-frameworks/src/matrix_defaults.rs` — wire `safe_default`/`resolve` into the
   framework dispatch fallback so an unmodelled selector on a known class answers the documented
   Cocoa default instead of echoing the receiver handle.
2. `crates/wineglass-frameworks/src/foundation_nsorderedset.rs` — decide wired vs rejected.

## Files changed (working tree only, no git writes)

- `crates/wineglass-frameworks/src/matrix_defaults.rs` — added `#[allow(dead_code)]` on
  `COMMON_GAME_CLASSES` and `NOOP_C_SYMBOLS` (reference catalogues, no consumer yet) so
  integration does not add dead-code noise to the shared build log. No logic change.
- `crates/wineglass-frameworks/src/foundation_nsorderedset.rs` — added a doc paragraph
  "Integration status (2026-12-21): NOT wired, and not intended to be" recording the rejection and
  the overlapping API. No logic change.
- `crates/wineglass-frameworks/src/lib.rs` — NOT touched (orchestrator-only). Patch below.

## Test output

Unit tests of the module, run standalone because the file is not in the crate module tree yet
(no `mod matrix_defaults;`), so no `cargo test` filter can reach it:

```
$ rustc --edition 2021 --test matrix_defaults.rs -o md_test2 && ./md_test2
running 3 tests
test tests::defaults_resolve ... ok
test tests::selector_buckets_do_not_conflict ... ok
test tests::lists_have_no_duplicates_or_placeholders_in_wrong_bucket ... ok
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```

One cargo run was already queued when the freeze arrived; left to finish, result below. It is
baseline evidence for the already-wired ordered set, not for my patch:

```
$ TMPDIR=/home/mxxme/.wg-scratch/wg_found /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked ordered
test foundation_nsmutableorderedset::tests::insertion_keeps_order_and_uniqueness ... ok
test foundation_nsmutableorderedset::tests::replace_refuses_to_create_a_duplicate ... ok
test foundation_nsmutableorderedset::tests::unsupported_selectors_are_ranked_logged_and_answer_nil ... ok
test foundation_nsmutableorderedset::tests::foreign_receivers_are_left_to_generic_dispatch ... ok
test result: ok. 15 passed; 0 failed; 0 ignored; 0 measured; 965 filtered out
```

## 1. matrix_defaults — patch (orchestrator applies)

### 1a. Declare the module

`matrix_defaults` is not in the module tree, which is why the file is inert today. Add one line
(alphabetically between `mod gles;` and `mod nsdata_storage;`, lib.rs ~line 81-82):

```diff
 mod gles;
+mod matrix_defaults;
 mod nsdata_storage;
```

### 1b. Use it in the instance dispatch fallback

Exact site: `install_framework_stubs`, the last arm of the instance-selector `match`, lib.rs
line 3761-3764 today (`let res = g.objc.dispatch` is unique in the file, so the context is
unambiguous):

```diff
                     "length" => {
                         let len = g
                             .strings
                             .get(&receiver)
                             .map(|s| s.len())
                             .or_else(|| g.data_blobs.get(&receiver).map(|b| b.len()))
                             .unwrap_or(0);
                         StubOutcome::Return(len as u64)
                     }
                     _ => {
                         let res = g.objc.dispatch(receiver, &sel_name, &a.args[2..]);
-                        StubOutcome::Return(res)
+                        // Unmodelled selector on a known object: answer the
+                        // documented Cocoa default (scalar getter 0, object
+                        // getter nil, BOOL NO/YES per Apple's contract) instead
+                        // of echoing the receiver handle as x0.
+                        // `dispatch` still runs first so the unhandled-selector
+                        // log line is unchanged for every unmodelled call.
+                        match matrix_defaults::resolve(&sel_name, receiver) {
+                            Some(value) => StubOutcome::Return(value),
+                            None => StubOutcome::Return(res),
+                        }
                     }
                 }
```

Nothing else in the file needs to change; `resolve` and `safe_default` are `pub(crate)` and take
no state, so there is no new field in `FrameworkState` and no borrow conflict (`receiver` and
`sel_name` are plain locals at that point).

### Why this is not a behaviour regression for selectors already handled

Order inside the instance path, verified by reading `install_framework_stubs`:
1. guest IMP lookup (`lookup_guest_imp(&cls_name, &sel_name)`) — guest implementations win, untouched;
2. ~60 `*::instance_message` module calls (`foundation_http` … `uikit_uigesturerecognizer_long_press`);
3. the big `match sel_name.as_str()` (~200 arms: `retain`, `init`, `bounds`, `frame`, `objectAtIndex:`,
   `isKindOfClass:`, …);
4. only then the `_ =>` arm I patch.

Any selector answered in 1-3 returns before the arm, so its x0 is unchanged. Concretely, list
members that *are* already answered earlier and therefore keep their current value include
`isEqual:` (15 files), `setDelegate:` (9), `setName:` (7), `synchronize`, `removeObserver:`,
`registerDefaults:`, `setThreadPriority:`, `init`, `retain`, `autorelease`, `setContentScaleFactor:`,
`objectForKey:` (when the receiver is a known dictionary), `isKindOfClass:`/`isMemberOfClass:`
(real class walk), `isMainThread` (real `on_main_thread` flag), `count`, `length`.

`g.objc.dispatch(...)` is still called first, so `ObjcRuntime::dispatch_log` content is
byte-identical — the wineglass-objc test that asserts `dispatch_log` entries stays valid.

For every selector *not* in a matrix_defaults bucket the arm is unchanged: `resolve` returns
`None` and we return `res`, exactly the old value (today `dispatch` returns `receiver`).

### Behaviour that does change (honest list)

- Object getters in `ZERO_SELECTORS` that were never modelled now answer nil instead of a non-zero
  handle: `objectForKey:`/`stringForKey:` on a non-dictionary, `accelerometerData`, `gyroData`,
  `currentLocation`, `location`. Nil is the documented answer for "no value".
- Void setters (`setAlpha:`, `setHidden:`, `setVolume:`, `setCurrentTime:`, `drain`, `layoutIfNeeded`)
  answer 0 instead of the receiver. A void method's x0 is not read by a correct callee, so this is
  not observable guest behaviour; it only makes the log/return consistent.
- `openURL:` answers 0 (failure) instead of a truthy handle — truthful on a headless host.
- `synchronize` — if it ever reaches the fallback (the NSUserDefaults module answers it today) it
  would answer NO. Flagged: that would claim a failed save; the module path avoids it.
- `respondsToSelector:` answers 1. Today it answers `receiver` (also truthy), so truthiness is
  unchanged; a guest that probes and then calls gets the same lenient default instead of a trap.
  This is matrix_defaults' documented intent, not a new hazard.

### Risk I did not resolve

The list is a hand-written catalogue. `safe_default` only fires for exact selector spellings, so a
typo in the list is silently dead. The two guard tests (`selector_buckets_do_not_conflict`,
`lists_have_no_duplicates…`) cover duplication/conflict, not spelling. Only real guest traffic can
confirm a spelling, and no device/desktop run happened here.

## 2. foundation_nsorderedset — REJECTED (do not wire)

Reason, concretely:

- **No guest entry point.** The module is a standalone data structure: `pub struct OrderedSet` with
  `new/from_objects/count/contains/add/insert/remove_at/replace_at/set_at/set_subscript/exchange/…`.
  Unlike `foundation_nsmutableorderedset.rs` it has no `class_message`, no `instance_message`, and no
  host trait (`OrderedSetHost`) — nothing the dispatcher can call. Wiring it means writing a second
  dispatch mapper of ~40 selectors, not applying a 2-line hook.
- **Duplicates the wired storage for the same two classes.** `foundation_nsmutableorderedset.rs`
  already answers both `CLASS = "NSOrderedSet"` and `MUTABLE_CLASS = "NSMutableOrderedSet"` from one
  `OrderedSets` registry (15 passing tests above), with the same selectors this module documents:
  `insertObject:atIndex:`, `setObject:atIndexedSubscript:`, `setObject:atIndex:`,
  `replaceObjectAtIndex:withObject:`, `addObjectsFromArray:`, `removeObjectsInArray:`,
  `objectAtIndex:`, `containsObject:`, `indexOfObject:`, `count`, `firstObject`, `lastObject`,
  `array`, `removeObject:`, `removeObjectAtIndex:`, `exchangeObjectAtIndex:withObjectAtIndex:`.
  Wiring both would give one guest class two storages that cannot see each other's members.
- **No tests.** `grep -c '#\[test\]'` = 0 in this file vs 14 in the wired module, so the "its tests
  are meaningful" question has no positive answer; nothing would catch a bad adapter.
- **The few distinct selectors belong in the wired module.** `orderedSetWithObject:`,
  `orderedSetWithObjects:`, `initWithObject:`, `initWithObjects:`, `indexOfObjectIdenticalTo:`,
  `isEqualToOrderedSet:`, `hash`, `isEmpty` are genuinely not answered by the wired module (it logs
  them as unsupported). They are cheap additions there — one match arm each over the existing
  `OrderedSets` registry plus a test — and must not be a second registry.

So: rejected as a wiring target; retained as documented semantics only. This is recorded in the
module's own doc header.

## Requested integration (exact patches)

1. lib.rs: add `mod matrix_defaults;` (diff 1a above).
2. lib.rs: replace the instance dispatch fallback arm (diff 1b above, lib.rs line 3761-3764).
3. No change for `foundation_nsorderedset.rs`; do not add it to the module tree.

Both patches touch `crates/wineglass-frameworks/src/lib.rs`, which I did not edit. After applying,
the verification to run is `test -p wineglass-frameworks --offline --locked matrix_defaults`
(the 3 unit tests) plus the full crate suite for regression.

## Blockers

- Cargo frozen before the patch could be compiled, and lib.rs is orchestrator-only, so the wiring is
  compile-checked by reading only. Status is PARTIAL, not WIRED.
- Not device-tested (no APK push path from here, and the freeze).

## Exact next step

Orchestrator applies the two lib.rs hunks, then runs
`TMPDIR=/home/mxxme/.wg-scratch/<x> /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked`
and expects no new failures plus `matrix_defaults::tests` 3 passing. If a guest regression appears
in an unmodelled getter, the candidate cause is a spelling in `ZERO_SELECTORS`/`NOOP_SELECTORS`.
