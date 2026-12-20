# foundation_strings (#28)

## Scope
Audit/fix NSString/NSData formatting and string helpers in foundation_data.rs, foundation_format.rs (nsdata_storage.rs, c_strings.rs audited, unchanged).

## Files changed
- crates/wineglass-frameworks/src/foundation_format.rs: stringWithFormat now supports %@ (nil -> "(null)"; NSString / constant CFString), %s (nil-safe, precision), %c, %C, %p, %f/%F/%e/%E/%g/%G (doubles from Darwin variadic stack slots), `*` width/precision, plus existing ints (%d %i %u %o %x %X, h/hh/l/ll/z/j/t/q). %n and positional (%1$d) still rejected. Tests added; old "%s must fail" test case replaced by "%q".
- crates/wineglass-frameworks/src/foundation_data.rs: new pure helpers (not wired): utf16_len, substring (UTF-16 offsets, rejects split surrogates), range_of (case-insens/literal/backwards/anchored), compare (incl. numeric, UTF-16 order), components, has_prefix/suffix, encode/decode (UTF-8, ASCII, Latin1, UTF-16 BOM/LE/BE), base64 encode/decode (strict/ignore-unknown), subdata. Unit tests included.

## Commands run
- /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked --lib foundation... (x3): FAILED to build, not due to my files. First wineglass-host sandbox.rs:371 `Kind: Ord` (other agent), later wineglass-runtime missing cpu/pthreads/dispatch.rs module (other agent mid-edit).
- Standalone rustc --test of the foundation_data.rs helper section (extracted, super->pub): 7 passed.

## Test output
helpers: `test result: ok. 7 passed; 0 failed` (standalone, not via cargo).
foundation_format.rs new code and tests: NOT compiled/run (blocked by workspace build errors). Treat as unverified.

## Measured evidence
Standalone -O bench, 750-char non-ASCII string, utf16_len + failed range_of x20000: 20.2 ms (~1 us/iter). No before numbers: these helpers did not exist.

## Audit findings (lib.rs, orchestrator-owned)
1. BUG: `length` handler (lib.rs ~2697) returns UTF-8 byte length for strings; NSString length is UTF-16 units. Wrong for any non-ASCII/non-BMP.
2. No handlers for rangeOfString:, substringWithRange:/ToIndex:/FromIndex:, componentsSeparatedByString:, hasPrefix:/hasSuffix:, compare:, isEqualToString:, base64, subdataWithRange:, appendData:/appendBytes: on mutable data (only the objc.dispatch fallback).
3. cStringUsingEncoding: only 1 and 4; Latin1 (5) and UTF-16 cases return nil; ASCII with non-ASCII text should return nil but returns bytes.
4. nsdata_storage::read clones the whole /app resource Vec per read (could return Arc).

## Blockers
Workspace does not build currently due to other agents' in-flight edits; my format changes uncompiled.

## Requested integration (lib.rs)
- "length": for strings use `foundation_data::utf16_len(s)` instead of `s.len()` (data keeps byte len).
- Wire the helpers above into objc_msgSend selector match (they are #[allow(dead_code)] and ready); `cStringUsingEncoding:` for 1 should require `text.is_ascii()`.

## Exact next step
Once the tree builds: `/tmp/wg-build.sh test -p wineglass-frameworks --offline --locked --lib foundation`, fix any compile errors in foundation_format.rs, then wire the lib.rs items.
