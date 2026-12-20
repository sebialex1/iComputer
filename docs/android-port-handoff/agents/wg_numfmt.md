# wg_numfmt — NSNumberFormatter failing unit tests

## Scope

`crates/wineglass-frameworks/src/foundation_nsnumberformatter.rs` only: fix the 2 failing unit tests
(`digit_limits_follow_the_documentation`, `currency_and_sign_affixes`) to real
`NSNumberFormatter`/ICU semantics. One failure was an implementation bug, one was a wrong test
expectation.

## Files changed

- `crates/wineglass-frameworks/src/foundation_nsnumberformatter.rs`
  - `set_minimum_fraction_digits`: raise `maximum_fraction_digits` when the new minimum exceeds it (ICU digit-limit invariant).
  - `set_maximum_fraction_digits`: lower `minimum_fraction_digits` when the new maximum drops below it (same invariant, other direction).
  - `currency_and_sign_affixes`: expected `-$12.35` / `($12.35)` corrected to `-$12.34` / `($12.34)`, with the half-even tie rule documented in the test comment.

No other file touched. No git operations.

## Commands run

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_numfmt \
  /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked nsnumberformatter -- --nocapture
```

## Test output

```
running 15 tests
test foundation_nsnumberformatter::tests::always_shows_decimal_separator ... ok
test foundation_nsnumberformatter::tests::currency_and_sign_affixes ... ok
test foundation_nsnumberformatter::tests::digit_limits_follow_the_documentation ... ok
test foundation_nsnumberformatter::tests::half_even_uses_kept_digit_parity ... ok
test foundation_nsnumberformatter::tests::rounding_modes_at_ties ... ok
...
test result: ok. 15 passed; 0 failed; 0 ignored; 0 measured; 781 filtered out; finished in 0.00s
```

Before the fix: `13 passed; 2 failed`, with
`left: "123.00000" right: "123.45600"` and `left: "-$12.34" right: "-$12.35"`.

## Cross-check against real ICU (measured)

Node 26 ships full ICU (78.3). `Intl.NumberFormat` is ICU `NumberFormat`, so these are real ICU
outputs, not hand-derived:

| case | ICU output | now expected by the test |
| --- | --- | --- |
| 123.456, minFrac 5, maxFrac 5 | `123.45600` | `123.45600` |
| 123.456, maxFrac 2 | `123.46` | `123.46` |
| 2.5, maxFrac 0, halfEven | `2` | `2` |
| 3.5, maxFrac 0, halfEven | `4` | `4` |
| currency 1234.5678 | `$1,234.57` | `$1,234.57` |
| decimal 1234.5678 | `1,234.568` | `1,234.568` |
| percent 0.123 | `12%` | `12%` |
| currency -12.345 | `-$12.34` | `-$12.34` |

## Per-fix justification

### 1. `digit_limits_follow_the_documentation` — implementation was wrong, test was right

With `maximumFractionDigits == 0` (the `none` style default) and `minimumFractionDigits` raised to
5, the old code kept `max = 0`, so the fraction was rounded away to nothing and then zero-padded:
`123.456` became `123.00000`. ICU's contract is that the two limits obey an invariant at all times:
"minimumFractionDigits must be <= maximumFractionDigits. If the new value for minimumFractionDigits
exceeds the current value of maximumFractionDigits, then maximumFractionDigits will also be set to
the new value" ([ICU NumberFormat](https://unicode-org.github.io/icu-docs/apidoc/dev/icu4j/com/ibm/icu/text/NumberFormat.html),
[Android ICU NumberFormat](https://developer.android.com/reference/android/icu/text/NumberFormat.html)),
and symmetrically a lowered maximum lowers the minimum
([ICU4J DecimalFormat source](https://unicode-org.github.io/icu/userguide/dev/reports/icu4j_coverage/html/com.ibm.icu.text/DecimalFormat.java.html)).
`NSNumberFormatter` is ICU-backed, so it behaves the same. With the invariant enforced the result is
`123.45600`, which is exactly what ICU prints (measured above). Both halves of the invariant are now
implemented, so the failure cannot reappear through `setMaximumFractionDigits` either.

### 2. `currency_and_sign_affixes` — test was wrong, implementation was right

`-12.345` at two fraction digits is the tie case. The default rounding mode is half-even, and
"round towards an even number if equidistant" keeps the already-even kept digit `4`, giving `12.34`
([Apple: NumberFormatter.RoundingMode.halfEven](https://developer.apple.com/documentation/foundation/numberformatter/roundingmode-swift.enum/halfeven.md)).
Real ICU agrees: `-$12.34` (measured above), because ICU rounds the shortest decimal representation,
exactly as this module documents it does. The old expectation `-$12.35` was a half-up result. Note
the binary double argument does not rescue it either: the nearest double to 12.345 is slightly
*above* the tie, so only an upward mode would produce `.35` — not half-even. Test corrected, not
weakened: the same input and the same two assertions remain, only the wrong expected strings changed,
and the tie rule is now documented in the test so the next reader cannot re-break it.

## Blockers

None.

## Requested integration

None. `lib.rs` already declares `mod foundation_nsnumberformatter;` (line 55) and dispatches
`foundation_nsnumberformatter::instance_message` (line 2650), and `FrameworkState.number_formatters`
is already in place, so the module and its guest path compile and run without orchestrator changes.

## Exact next step

Orchestrator: commit this file plus the single `.rs` change; no follow-up work is needed for this
task. Optional hardening outside this scope: apply the same min/max coupling to
`set_minimum_integer_digits` / `set_maximum_integer_digits`, which ICU specifies identically but no
current test exercises.
