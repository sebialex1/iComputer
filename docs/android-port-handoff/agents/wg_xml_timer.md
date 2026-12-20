# wg_xml_timer — NSXMLParser delegate delivery + NSTimer firing loop

## Scope

Two Foundation modules that already had state structs and message handlers but no
real callback path:

* `crates/wineglass-frameworks/src/foundation_nsxmlparser.rs` — `-[NSXMLParser parse]`
  parsed the document correctly and then only logged
  `delegate delivery deferred: N events`. The delegate object was never messaged.
* `crates/wineglass-frameworks/src/foundation_nstimer.rs` — timers were created and
  their properties worked, but nothing ever fired: `Timers::poll` was reachable only
  from tests, nothing registered a timer with `NSRunLoop`, and `fire` returned without
  calling the target.

Both modules were already declared in `crates/wineglass-frameworks/src/lib.rs`
(`mod` + `FrameworkState` field + `class_message`/`instance_message` dispatch), so no
hub registration was needed.

## Files changed

* `crates/wineglass-frameworks/src/foundation_nsxmlparser.rs`
* `crates/wineglass-frameworks/src/foundation_nstimer.rs`
* this log

No shared hub file (`lib.rs`, `stubs.rs`, `Cargo.*`, workflows, `foundation_nsrunloop.rs`)
was edited.

## What became real

### NSXMLParser delegate delivery

`parse` now plans one call per parsed event and drives them into the guest, in
document order, through the crate's existing guest-callback machinery
(`GuestCallback` / `GuestCallbackResult::Call`, the same pattern
`foundation_nsnotificationcenter` uses for observers):

1. `parse(data, options)` produces the ordered `Event` list (unchanged semantics).
2. `call_for` maps each event to its optional `NSXMLParserDelegate` selector, allocates
   the real argument objects (`NSString` via `FrameworkState::ns_string`, `NSData` in
   `data_blobs`, `NSDictionary` in `dictionaries`, `NSError` in `errors`) and resolves
   the delegate's guest IMP with `objc.lookup_guest_imp`. A selector the delegate does
   not implement is skipped, which is the documented optional-method behaviour.
3. `Deliver::drive` returns `StubOutcome::GuestCallback` for the first call and
   re-enters itself from the resume closure for the next, so the guest sees
   `didStartElement → foundCharacters → didEndElement` in order and the final result is
   `-[NSXMLParser parse]`'s BOOL.

Selectors now delivered: `parserDidStartDocument:`,
`parser:didStartElement:namespaceURI:qualifiedName:attributes:`,
`parser:didEndElement:namespaceURI:qualifiedName:`, `parser:foundCharacters:`,
`parser:foundIgnorableWhitespace:`, `parser:foundCDATA:`, `parser:foundComment:`,
`parser:foundProcessingInstructionWithTarget:data:`,
`parser:didStartMappingPrefix:toURI:`, `parser:didEndMappingPrefix:`,
`parser:parseErrorOccurred:`, `parserDidEndDocument:`.

### NSTimer firing

* Creation (`+scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:` and
  `+timerWithTimeInterval:...`) now calls `foundation_nsrunloop::register_timer`, so the
  run loop has the fire date, cadence (0 for one-shot, the real interval for repeating)
  and target/selector it needs. Without this, a guest `addTimer:forMode:` had nothing to
  attach.
* The scheduled form is placed on the current run loop in the default mode by the bridge
  itself, because Apple adds it there and the guest never sends `addTimer:forMode:`. It
  does this by driving the run-loop module's own `currentRunLoop` / `addTimer:forMode:`
  handlers, so scheduling logic stays in one place.
* `invalidate` now also calls `foundation_nsrunloop::forget_timer`, so an invalidated
  timer cannot still be delivered by the loop.
* `fire` delivers the callback immediately by tail-calling the guest IMP of the timer's
  selector (`CallGuestWithArgs`, x0 = target, x1 = selector, x2 = timer), and a
  non-repeating timer is invalidated by that fire while a repeating timer keeps its
  validity and schedule.
* `isValid` / `fireDate` are answered before the timer-table lookup, so a timer object
  that has fired or been invalidated reports NO / nil instead of falling through as an
  unhandled message.
* `setFireDate:` moves the run-loop deadline for the scheduled form (re-describing the
  timer and re-adding it, which replaces the loop's existing slot).
* `+scheduledTimerWithTimeInterval:repeats:block:` and `+timerWithTimeInterval:repeats:block:`
  are recorded in the ranked `[NSTimer:missing]` log instead of being answered with a
  fake timer: guest block invocation is not modelled in this bridge.

## Commands run and test output

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_xml_timer \
  /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked foundation_nsxmlparser -- --nocapture
running 19 tests
test foundation_nsxmlparser::tests::delegate_calls_follow_document_order_with_real_argument_objects ... ok
test foundation_nsxmlparser::tests::parse_drives_the_guest_delegate_instead_of_deferring_it ... ok
test foundation_nsxmlparser::tests::a_delegate_without_parser_methods_leaves_parse_as_a_plain_result ... ok
test foundation_nsxmlparser::tests::parse_error_reaches_the_delegate_with_the_domain_code ... ok
test result: ok. 19 passed; 0 failed; 0 ignored; 0 measured; 795 filtered out
```

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_xml_timer \
  /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked foundation_nstimer -- --nocapture
test foundation_nstimer::tests::scheduled_timer_fires_its_target_selector_when_the_run_loop_advances ... ok
test foundation_nstimer::tests::invalidating_a_scheduled_timer_removes_it_from_the_run_loop ... ok
test foundation_nstimer::tests::manual_fire_calls_the_guest_and_invalidates_a_nonrepeating_timer ... ok
test foundation_nstimer::tests::manual_fire_of_a_repeating_timer_keeps_it_valid_and_reports_its_interval ... ok
test foundation_nstimer::tests::an_unscheduled_timer_fires_only_after_add_timer_for_mode ... ok
test result: ok. 16 passed; 0 failed; 0 ignored; 0 measured; 964 filtered out
```

Both counts are the whole filtered module set (existing + new tests), run after the last
edit. `cargo check -p wineglass-frameworks` reported no error in either of my files; the
only errors seen during this task were in other agents' modules under concurrent edit
(`foundation_nsoperationqueue` signature, `uikit_uiscrollview_contentoffset`,
`uikit_uisegmentedcontrol`, `foundation_nsdateformatter`), which is why individual runs
were retried.

## New tests proving the paths

NSXMLParser:

* `delegate_calls_follow_document_order_with_real_argument_objects` — for `<a x="1">t</a>`
  the planned IMPs are startDocument, didStartElement, foundCharacters, didEndElement,
  endDocument in that order; x0 is the delegate, x2 is the parser, the element name and
  text resolve to "a"/"t", and the attributes dictionary holds `x → 1`.
* `parse_drives_the_guest_delegate_instead_of_deferring_it` — `parse` on a parser with a
  delegate that implements `parser:didStartElement:...` returns
  `StubOutcome::GuestCallback`.
* `a_delegate_without_parser_methods_leaves_parse_as_a_plain_result` — a delegate that
  implements nothing leaves `parse` returning 1, no fabricated calls.
* `parse_error_reaches_the_delegate_with_the_domain_code` — `<a></b>` delivers
  `parser:parseErrorOccurred:` with an `NSError` whose stored code is
  `ErrorKind::MismatchedTag.code()` and kind `tagNameMismatchError`.

NSTimer:

* `scheduled_timer_fires_its_target_selector_when_the_run_loop_advances` — a
  `+scheduledTimerWithTimeInterval:` timer with a real guest `tick:` IMP produces
  `CallGuestWithArgs(0x2000, [target, selector, timer, …])` from one
  `runMode:beforeDate:` pass.
* `invalidating_a_scheduled_timer_removes_it_from_the_run_loop` — after `invalidate`, the
  loop has no source left (next pass returns 0) and `isValid` is NO.
* `manual_fire_calls_the_guest_and_invalidates_a_nonrepeating_timer` — `fire` calls the
  guest, and `isValid` is NO afterwards.
* `manual_fire_of_a_repeating_timer_keeps_it_valid_and_reports_its_interval` — repeating
  timer stays valid and `timeInterval` still reports 0.5.
* `an_unscheduled_timer_fires_only_after_add_timer_for_mode` — a
  `+timerWithTimeInterval:` timer does not fire before `addTimer:forMode:` and fires on
  the next pass after it, proving the `register_timer` metadata path.

## Real guest call path now reached

* Guest `-[NSXMLParser parse]` → `foundation_nsxmlparser::instance_message` →
  `Event` list → `plan_calls` → `StubOutcome::GuestCallback` →
  guest delegate IMPs for each `NSXMLParserDelegate` method, in document order, with a
  real `NSDictionary` of attributes and a real `NSError` on failure.
* Guest `+[NSTimer scheduledTimerWithTimeInterval:target:selector:userInfo:repeats:]` →
  `foundation_nstimer::class_message` → `nsrunloop::register_timer` +
  `nsrunloop` `addTimer:forMode:` → guest `-[NSRunLoop runMode:beforeDate:]` →
  `engine::step` → `dispatch_first` → `CallGuestWithArgs(imp, [target, selector, timer])`,
  i.e. the target's selector really runs. `invalidate` and `fire` reach the guest too.

## Blockers

1. After the run loop itself delivers a one-shot timer's callback, the timer entry in the
   `NSTimer` table is not retired, so `isValid` would still answer YES until the guest
   calls `invalidate`. `fire` (the manual path) is correct; only the run-loop-driven path
   needs the one-line hook in `Requested integration` below. This is the reason the ledger
   row says the post-fire sync needs an orchestrator patch.
2. `setFireDate:` on a timer the guest attached itself (not the `+scheduled...` form)
   updates the reported fire date but cannot move the run loop's already-attached
   deadline, because the loop object and mode the guest attached to are not recorded in
   the `NSTimer` table (only the run loop module knows them). Documented in code at the
   `setFireDate:` arm instead of guessing a run loop.
3. Block-based timers (`...repeats:block:`) are not modelled: no guest block-invoke thunk
   is available here, so they log a ranked `[NSTimer:missing]` line rather than returning
   a fake timer. `NSXMLParser` has no timeout/`abortParsing`-during-callback semantics:
   the event list is produced before delivery, so `abortParsing` from inside a callback
   cannot truncate the sequence (unchanged from before; not fabricated).
4. Verification is compile-checked plus crate-test only. Nothing was measured on device;
   the installed APK is an older CI build.

## Requested integration

One optional hunk in `crates/wineglass-frameworks/src/foundation_nsrunloop.rs`
(orchestrator-only file) to retire a one-shot timer at its real fire. In
`fn dispatch_first`, after the destructuring of `first`:

```rust
    let engine::Action::Guest {
        target,
        selector,
        argument,
    } = first;
    // The run loop has just delivered this timer's callback; a non-repeating
    // timer invalidates itself at that moment, so the NSTimer table must stop
    // reporting it as valid with a past fire date.
    super::foundation_nstimer::note_delivered(g, argument);
```

The receiving function already exists and is verified by the compiler in this working
tree: `pub(super) fn note_delivered(g: &mut FrameworkState, timer: u64)` in
`foundation_nstimer.rs`. No `lib.rs` patch is needed for either module.

## Exact next step

Apply the `note_delivered` hunk above in `foundation_nsrunloop.rs`, then re-run
`cargo test -p wineglass-frameworks --offline --locked foundation_nstimer` and add one
focused test asserting `isValid` is NO immediately after a `runMode:beforeDate:` pass
delivered a non-repeating timer, to close blocker 1.
