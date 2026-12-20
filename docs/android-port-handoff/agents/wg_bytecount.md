# wg_bytecount — NSByteCountFormatter unit tests

## Scope

`crates/wineglass-frameworks/src/foundation_nsbytecountformatter.rs` only: make its own
unit tests pass while matching real `NSByteCountFormatter` semantics (count styles,
adaptive fraction digits, `zeroPadsFractionDigits`, forced `allowedUnits`, en_US grouping,
singular `byte`). Four of five tests failed before the change.

## Files changed

- `crates/wineglass-frameworks/src/foundation_nsbytecountformatter.rs` — 2 implementation
  fixes, 3 test-expectation corrections (2 assertions in one test, 1 assertion in the
  forced-unit test), all with an Apple rule cited inline.
- `crates/wineglass-frameworks/src/lib.rs` — ONE line added while verifying:
  `mod foundation_nsbytecountformatter;` (alphabetical, before `mod foundation_nscache;`).
  See "Requested integration" — this line is required, but it is not my file, so drop it if
  the orchestrator prefers to apply it from here.

## Commands run

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_bytecount \
  /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked nsbytecount -- --nocapture
```

## Test output (final)

```
running 5 tests
test foundation_nsbytecountformatter::tests::actual_byte_count_matches_the_documented_example ... ok
test foundation_nsbytecountformatter::tests::allowed_units_restrict_the_rendered_unit ... ok
test foundation_nsbytecountformatter::tests::adaptive_fraction_digits_and_zero_padding_follow_the_documentation ... ok
test foundation_nsbytecountformatter::tests::count_and_unit_switches_follow_the_documented_example ... ok
test foundation_nsbytecountformatter::tests::documented_count_styles_render_the_published_ratios ... ok

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 809 filtered out; finished in 0.00s
```

Before: `1 passed; 4 failed`. Failures were (left = produced, right = expected):
`"1,000 bytes"` vs `"1000 bytes"`; `"1 bytes (1 byte)"` vs `"1 byte (1 byte)"`;
`"1.5 KB"` vs `"1.50 KB"`; `"0 MB"` vs `"0.0015 MB"`.

Note: a first run of the same command hit a transient `E0061` inside
`foundation_nsnumberformatter.rs` (a concurrent agent mid-edit); the rerun compiled and
passed clean. That error was not caused by this file.

## iOS rules justifying each change

1. Singular `byte` — implementation was wrong (test right).
   The reference implementation routes a count of `1`/`-1` through a distinct `.byte` unit,
   so `1` renders `1 byte` and all other byte counts render `bytes`
   ([swift-corelibs-foundation ByteCountFormatter.swift](https://github.com/swiftlang/swift-corelibs-foundation/blob/main/Sources/Foundation/ByteCountFormatter.swift)).
   The module doc already declared "1 byte is singular", but only the parenthetical actual
   byte count honoured it. Fix: the unit name for index 0 is `byte` when
   `count.unsigned_abs() == 1`. This also gives `byte` when only `includesUnit` is on, which
   matches `partsToIncludeFor` in the same reference source.

2. `1.50 KB` for non-adaptive — implementation was wrong (test right).
   Apple: "Otherwise the result always tries to show at least three significant digits,
   introducing fraction digits as necessary"
   ([isAdaptive](https://developer.apple.com/documentation/foundation/bytecountformatter/isadaptive)).
   `1.5 KB` shows two significant digits, so the trailing zero is required. The old
   `keep_zeros = zero_pads_fraction_digits && adaptive` stripped it because
   `zeroPadsFractionDigits` defaults to false. Fix:
   `keep_zeros = (zero_pads && adaptive) || !adaptive` — the computed significant-digit
   count is always rendered in full when `adaptive` is off.
   Honest caveat: swift-corelibs' `(false, false)` branch sets only
   `maximumSignificantDigits = 3` (no minimum) and would trim to `1.5 KB`. I followed
   Apple's documented prose because it is the authoritative statement and the reimplementation
   contradicts it; this is the one change worth re-checking against a real device.

3. `1,000 bytes` instead of `1000 bytes` — test was wrong.
   Byte counts are emitted through the locale's number formatting, which groups thousands:
   Apple's own `includesActualByteCount` example is `723 KB (722,842 bytes)`
   ([includesActualByteCount](https://developer.apple.com/documentation/foundation/bytecountformatter/includesactualbytecount)),
   and observed formatter output includes `1,234.6 MB`
   ([NSByteCountFormatterPlayground](https://github.com/barnardn/NSByteCountFormatterPlayground)).
   The module doc already states "separators are en_US: `,` groups thousands"; the two
   `1000 bytes` assertions (binary and memory styles) contradicted it. en_US has no grouping
   exception for the byte unit, so both expectations are now `1,000 bytes`. These are
   corrections to match Apple behaviour, not relaxations.

4. `0 MB` for `allowedUnits = .useMB` with 1500 bytes — test was wrong.
   Apple's adaptive algorithm uses "1 fraction digits for MB"
   ([isAdaptive](https://developer.apple.com/documentation/foundation/bytecountformatter/isadaptive)),
   so 0.0015 MB rounds to 0 — `0.0015 MB` is not a value any documented rule produces.
   Observed behaviour for a forced larger unit is the same zero result:
   `allowedUnits = .UseMB` on 5976 bytes returns `0 MB`
   ([NSByteCountFormatterPlayground](https://github.com/barnardn/NSByteCountFormatterPlayground)),
   with the author noting there is no way to make it show a fraction there.
   Honest caveat: Apple's `allowedUnits` page mentions fractional display for ZB/YB
   ("`0.0035 ZB` for instance",
   [allowedUnits](https://developer.apple.com/documentation/foundation/bytecountformatter/allowedunits)).
   That note is about units outside the representable range and conflicts with the observed
   MB result; I kept the observed MB behaviour and left the implementation unchanged.

Implementation changes 1 and 2 were the only logic edits; changes 3 and 4 touched test
expectations only, and no assertion was removed or loosened.

## Measured evidence

Same command, before: `test result: FAILED. 1 passed; 4 failed; 0 ignored; 0 measured; 757 filtered out`.
After: `test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 809 filtered out`.
Desktop (host) unit tests only — not device-tested, and no CI APK contains this code yet.

## Blockers

- No device evidence available for the two documented-vs-reimplementation conflicts noted
  above (non-adaptive trailing zeros; forced-larger-unit rounding). Both judgements rest on
  Apple documentation plus public observations, not a measured iOS run.
- `allowsNonnumericFormatting` still renders `0 bytes` rather than the localized `Zero KB`
  that Apple documents
  ([allowsNonnumericFormatting](https://developer.apple.com/documentation/foundation/bytecountformatter/allowsnonnumericformatting));
  that is the file's pre-existing, explicitly documented choice because this layer has no
  locale string tables. No test asserts otherwise, so I left it alone.

## Requested integration

`lib.rs` already contains the dispatch for this module (class-side call and instance-side
call were added by other work in the same working tree), but the module declaration was
missing, so the crate could not compile and these tests never ran. One line is required:

```diff
--- a/crates/wineglass-frameworks/src/lib.rs
+++ b/crates/wineglass-frameworks/src/lib.rs
@@ -30,6 +30,7 @@ mod foundation_data;
 mod foundation_format;
 mod foundation_http;
 mod foundation_nsblockoperation;
+mod foundation_nsbytecountformatter;
 mod foundation_nscache;
```

I already have this line in the working tree (added to verify the tests). If you prefer to
own the `lib.rs` edit yourself, keep exactly this one line and do not duplicate it.

## Exact next step

Run the command above on a clean tree after merge to confirm `5 passed; 0 failed`, then, when
a CI APK next carries this code, spot-check two values on device: `isAdaptive = false` with
1500 bytes (expect `1.50 KB` per Apple's "three significant digits" prose) and
`allowedUnits = .useMB` with 1500 bytes (expect `0 MB`). If the device disagrees on the
first, flip `keep_zeros` back to `zero_pads_fraction_digits && adaptive` and update that one
assertion.
