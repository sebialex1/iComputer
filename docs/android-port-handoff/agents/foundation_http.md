# foundation_http (#3)

## Scope
Foundation HTTP gaps: cache policies 3-6, HTTPBody/POST, allHeaderFields, NSURLErrorDomain errors with userInfo and distinct codes, bounded redirects, gzip/deflate decoding.

## Files changed
None by this run. crates/wineglass-frameworks/src/foundation_http.rs already contains all of the above at HEAD (git diff is empty). Host https transport untouched.

## Commands run
/tmp/wg-build.sh test -p wineglass-frameworks --offline --locked foundation_http

## Test output
running 8 tests ... test result: ok. 8 passed; 0 failed
Covers: policies 3..=6 non-nil (7 and NaN timeout nil); POST body/method/headers + allHeaderFields; redirects (302 POST->GET, limit MAX_REDIRECTS=10 -> -1007); gzip/deflate decode and bad gzip -> -1015; error codes -1001/-1002/-1003/-1004/-1009/-1200 with NSURLErrorDomain, NSLocalizedDescription, NSErrorFailingURLKey in strict and legacy modes; strict mode keeps https-only and host policy.

## Measured evidence
Desktop unit tests only; not device-tested.

## Blockers
None.

## Requested integration
None.

## Exact next step
Orchestrator: verify the HEAD commit includes these changes; push a CI APK for device testing.
