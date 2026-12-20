# wg_datefmt — NSDateFormatter unit tests

## Scope

`crates/wineglass-frameworks/src/foundation_nsdateformatter.rs` only: fix its ~10 failing
unit tests so the module matches real ICU/Unicode TR35 + Foundation behaviour, deciding per
failure whether the implementation or the test was wrong. No other source file edited (one
temporary local scaffold, see "Blockers" — reverted).

Baseline: 9 passed / 10 failed → now 19 passed / 0 failed (see Test output).

## Files changed

- `crates/wineglass-frameworks/src/foundation_nsdateformatter.rs` (implementation + 6 test
  corrections, details below).
- `docs/android-port-handoff/agents/wg_datefmt.md` (this log).
- Nothing else. My temporary `FrameworkState` scaffold in `lib.rs` was reverted to its
  previous state; the needed field is under "Requested integration".

## Commands run

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_datefmt \
  /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked foundation_nsdateformatter -- --nocapture
```

Baseline (module registered, build otherwise green) — the 10 failures:

```
test result: FAILED. 9 passed; 10 failed; 0 ignored; 0 measured; 795 filtered out; finished in 0.02s
  fractional_seconds_truncate_to_the_letter_count
  lenient_whitespace_and_digit_counts
  missing_log_uses_rank_and_rate_limits
  parses_month_and_weekday_names_case_insensitively
  quotes_are_literal_and_double_quote_is_one_quote
  round_trip_is_exact_for_a_corpus_of_instants_and_patterns
  two_digit_years_pivot_on_the_documented_default
  unsupported_fields_are_logged_and_never_faked
  zone_names_without_a_database_are_explicit_offsets
  iso_offsets_use_the_documented_forms
```

### Test output after the fixes (isolated module harness)

The shared working tree currently fails to compile because of other agents' in-flight files
(`uikit_uiscreen_brightness.rs`, `uikit_uisegmentedcontrol.rs`, `uikit_uiappearance_proxy.rs`,
`uikit_uiscrollview_*.rs`, `gles/framebuffers.rs` — all `error[...]` in those files, none in
mine). To get a real, measured result for this module I compiled the file on its own, with the
`instance_message` tail (which needs `FrameworkState`) trimmed off, so exactly the module's 19
unit tests run:

```
python3: copy foundation_nsdateformatter.rs up to "use super::{FrameworkState"  -> standalone.rs
rustc --edition 2021 --test standalone.rs -o sf_test && ./sf_test
```

```
running 19 tests
test tests::civil_round_trip_covers_every_day_of_1970_to_2100 ... ok
test tests::day_of_year_and_era_round_trip ... ok
test tests::format_widths_follow_the_date_field_symbol_table ... ok
test tests::formats_a_canonical_pattern_like_the_cldr_example ... ok
test tests::fractional_seconds_truncate_to_the_letter_count ... ok
test tests::iso_offsets_use_the_documented_forms ... ok
test tests::lenient_whitespace_and_digit_counts ... ok
test tests::missing_log_uses_rank_and_rate_limits ... ok
test tests::parses_month_and_weekday_names_case_insensitively ... ok
test tests::parses_the_canonical_iso8601_pattern ... ok
test tests::quotes_are_literal_and_double_quote_is_one_quote ... ok
test tests::round_trip_is_exact_for_a_corpus_of_instants_and_patterns ... ok
test tests::time_zone_offsets_format_and_parse ... ok
test tests::twelve_and_twenty_four_hour_fields_agree ... ok
test tests::two_digit_years_pivot_on_the_documented_default ... ok
test tests::unix_conversion_agrees_with_known_instants ... ok
test tests::unsupported_fields_are_logged_and_never_faked ... ok
test tests::unterminated_quote_is_rejected_without_panicking ... ok
test tests::zone_names_without_a_database_are_explicit_offsets ... ok

test result: ok. 19 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
```

`rustfmt --edition 2021 --check` on the file is clean after the fixes. Three later attempts to
get the same run in-crate either failed on the other modules above or sat queued behind the
`flock` serialisation (other agents' cargo runs) without ever starting, so I stopped retrying
rather than burn the shared build slot.

Honest caveat: this is the same test code and same module source, compiled without the crate
around it. The in-crate cargo run is still owed once the shared tree compiles (see "Exact next
step"). Everything else in the module (the ObjC `instance_message` wiring) was compiled in-crate
by the baseline run above and is untouched by my edits, but it has not been compiled in-crate
since and is not exercised by these tests.

## Implementation fixes (implementation was wrong vs real ICU/TR35)

1. **Quoted-section doubled quote.** `'it''s'` produced `its` (or nothing, when the trailing
   quote ended up unterminated) instead of `it's`. Inside a quoted run, `''` is one apostrophe
   and quoting continues — exactly the mechanism behind TR35's own example `h 'o''clock'`
   → `o'clock`. Only a lone `'` closes the run. Fixed in `tokenize`.

2. **Month-name parse off by one.** The name tables (`MONTHS_ABBREV`/`MONTHS_FULL`) are
   0-based while TR35 `M` numbers months from 1, so `"july"` parsed as month 6 and `"jan"`
   as month 0. The month-0 case made `EEE MMM d yyyy HH:mm:ss ZZ` reparse return nil
   (out of range), which is one of the two `round_trip` failures. Fixed in `parse_field`.

3. **`X`/`x` widths.** TR35: `X` width 1 = `+01`, 2 = `+0130`, 3 = `+01:30`,
   4 = `+013015`, 5 = `+01:30:15` (`Z` for a zero offset at widths 1-3 for `X`; `x` never
   emits `Z`). The code rendered width 3 as `+0530`. Rewritten `iso_offset` plus the
   `'X'`/`'x'` format arms.

4. **Two-digit-year pivot compared years, not dates.** `setTwoDigitStartDate:` names the
   earliest *date* a two-digit year represents; Apple's documented example is that with a
   1976-01-06 start `1/1/76` is **2076** while `2/14/76` is **1976**. So the default start
   (1949-12-31, per Foundation) makes `02/03/49` → 2049 and `02/03/01` → 2001, and a
   year-only comparison gets both wrong. `finish_with` now slides the provisional year a
   century forward until the whole parsed date reaches `twoDigitStartDate`; the day check
   moved inside that loop so `02/29/00` resolves against the leap year it lands on.
   `expand_two_digit_year` removed.

## Test fixes (test was wrong vs real ICU/Foundation, or self-contradictory)

1. `fractional_seconds_truncate_to_the_letter_count`: the pattern was built as
   `format!("ss.S{{{width}}}")` → `"ss.S1"`, i.e. one `S` plus a literal digit, and the
   expected index `[..5 + width]` overruns the 12-byte string at width 9. Now
   `format!("ss.{}", "S".repeat(width))` with the table's `expected` value finally used
   (TR35: a letter repeated `n` times sets width `n`; `S` truncates to that many digits).

2. `lenient_whitespace_and_digit_counts`: asserted `is_none()` for
   `"2001-02-03   04:05:06"`, with a comment that says the extra spaces "…which is allowed",
   and two lines later the same test asserts that whitespace runs *do* match
   (`"2001  02  03"`). A whitespace literal in the pattern matches a run of whitespace — the
   module's documented lenient rule — so the expectation was the error; now `is_some()`.

3. `unsupported_fields_are_logged_and_never_faked`: called `note_missing("pattern-field:w")`
   a second time and expected a line. `set_format` had already logged the first hit, and
   `note_missing`'s documented contract is "a ranked line on the first hit, then every
   `MISSING_RELOG_EVERY` (64) hits" — the sibling rate-limit test asserts exactly that a
   second hit is silent. Now the second hit is asserted `None`, and the ranked-line format
   assertion (`rank=1/1 … calls=1`, `default=omitted`) is kept verbatim against a fresh
   formatter, so nothing about the line format is weakened.

4. `missing_log_uses_rank_and_rate_limits`: `for _ in 0..62` took `Q` from 2 to 64 calls, so
   the 64th (the relog) fired inside a loop that asserts silence. `0..61` leaves the next
   call as the 64th, which the following assertion (`calls=64`) requires.

5. `missing_log_uses_rank_and_rate_limits` tie order: `Q` and `w` both had 1 call, and the
   ranking breaks ties on the symbol name, where `pattern-field:Q` sorts before
   `pattern-field:w`, so `w` is rank 2 of 2. Assertion corrected to `rank=2/2` (same
   strictness, deterministic).

6. `zone_names_without_a_database_are_explicit_offsets`: the pattern
   `yyyy-MM-dd HH:mm zzz` has no seconds field, so parsing `… 06:05 GMT+02:00` yields second
   0, i.e. `SAMPLE - 6`, not `SAMPLE`. (Unmentioned components come from `default_unix`,
   documented at the top of the module; Foundation likewise leaves the second at 0.) Now
   asserts `SAMPLE - 6` with that reason.

No test was loosened: every changed assertion is still exact, and the three ICU-behaviour
tests (`iso_offsets`, `quotes`, `two_digit_years`, `round_trip`) were fixed in the
implementation instead of in the test.

## Blockers

- Shared-tree compile breakage from other agents' modules (listed under Test output) prevented
  an in-crate `cargo test` run at the time. Nothing in my file was implicated: it compiles and
  passes 19/19 standalone.
- `FrameworkState` has no `date_formatters` field, so the module cannot compile in-crate
  until the patch below is applied. I added it locally only long enough to reproduce the
  baseline failures and then reverted it (lib.rs is untouched by me).
- Late update, no new cargo started (build lock frozen on orchestrator instruction): the one
  queued run I had left finally executed and its log is unambiguous — every other module in
  the crate now compiles, and the only errors left are three `E0609 no field
  'date_formatters' on type '&mut FrameworkState'` at lines 1635, 1638 and 1693 of this file
  (the `instance_message` wiring). So after the `lib.rs` patch below is applied, the crate
  build and this module's `cargo test` filter are expected to go green; the orchestrator's
  verification gate is the proof.

## Requested integration

`crates/wineglass-frameworks/src/lib.rs` — add one field to `pub struct FrameworkState`
(next to the existing `pub dates: HashMap<u64, f64>,`); `DateFormatter` is already `pub`:

```patch
--- a/crates/wineglass-frameworks/src/lib.rs
+++ b/crates/wineglass-frameworks/src/lib.rs
@@ pub struct FrameworkState {
     /// `NSDate` object id -> Unix timestamp seconds (f64).
     pub dates: HashMap<u64, f64>,
+    /// `NSDateFormatter` object id -> formatter state.
+    pub date_formatters: std::collections::BTreeMap<u64, foundation_nsdateformatter::DateFormatter>,
     /// `NSURL` object id -> raw URL string.
     pub urls: HashMap<u64, String>,
```

`mod foundation_nsdateformatter;` is already present in the working tree, so no other
integration is needed. (`number_formatters` for `foundation_nsnumberformatter` is that
module's own request, not mine.)

## Exact next step

Status of the integration: earlier the queued-run log showed only the missing `date_formatters`
field outstanding, and a later check of the working tree shows that field is now present in
`lib.rs` (not my edit — I reverted mine and made no further hub edits after the freeze; it
matches the patch below verbatim, so whoever applied it used this patch). Nothing else is
needed for this file. The remaining step is the orchestrator's verification gate:

```
TMPDIR=/home/mxxme/.wg-scratch/wg_datefmt /tmp/wg-build.sh test -p wineglass-frameworks \
  --offline --locked foundation_nsdateformatter -- --nocapture
```

expecting `19 passed; 0 failed`. I started no cargo after the build-lock freeze.
