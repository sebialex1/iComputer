# 2026-12-20 integration review

The checkout, not agent status text, decides these classifications. An untracked
`.rs` file is not integrated merely because a report calls it DONE.

## Integrated and pushed

Ten modules are wired to production paths, compiled in their crate, and tested.
`13c32d3` is the final batch SHA; the later poll edit remains uncommitted.

| Row(s) | Module | Verification | Precise queue status |
|---|---|---|---|
| T005 | `net/gzip_decode.rs` | Plain and HTTPS response call sites; 11 tests | done (device behavior untested) |
| T006 | `net/chunked.rs` | Replaces lenient inline decoder; 8 tests | done |
| T012 | `net/ipv6_url.rs` | Host header and redirect authority fixes; 12 tests | done |
| T027 | `net/body_bound.rs` | Bounded head/body and short-body failure; 23 tests | done |
| T031 | `foundation_nsuserdefaults.rs` | Class/instance dispatch, crate-visible glue, Clone store, 12 tests | done for listed call set |
| T038 | `foundation_nslock.rs` | Class/state dispatch and 8 tests | partial: unsupported contended waits |
| T039 | `foundation_nsrecursivelock.rs` | Session reset and dispatch, 9 tests | partial: no contended waits; worker identity approximate |
| T062 | `foundation_nsnull.rs` | Singleton identity and class/instance dispatch, 8 tests | partial: coded behavior as module describes; no archive integration |
| T065 | `foundation_nscache.rs` | Per-session store, Clone model, 15 tests | partial: unsupported delegate and policy paths |
| T084 | `foundation_nsurlrequest_mutable_copy.rs` | Fixed `super` imports, visibility, Clone and f64 ABI bits; 6 tests | partial: no body-stream support |

Corrections found by real crate compilation include the previously reverted
`pub(super)` re-export problem, `super::*` versus child-module imports,
missing Clone types, `StubArgs` not re-exported by `super::*`, and an
`f64`/`ReturnFloat(u64)` ABI error in the mutable URL request module.
Foundation HTTP's eight existing compatibility tests pass. HTTP decoding also
passes 88 focused host network tests. `cargo fmt --all -- --check` passes,
and the Android arm64 check passes.

## Reports classified by actual model, integration and syntax

### Partial / wired work outside a narrow call set

T005, T012, T031, T062, T065, T084 have useful narrow behavior but no claim of
complete APIs or device verification. T038 and T039 explicitly cannot block a
guest caller, so the full row acceptance is partial. T006 and T027 are scope
complete in code; HTTPS body bound was already enforced independently.

### Partial / genuine model but no integrated guest-visible effect yet

T001 and T002 require guest file read hooks, not just a stat shim. T003 and
T004 require coordinated asynchronous delegate and task delivery; replacing a
synchronous resume with a thread would change observable ordering. T008 needs
redirect-policy integration and HTTPS path authorization. T009 and T016 need
NSError integration; T010 needs guest socket options and a review of the existing
non-blocking transfer contract. T011 needs real guest getaddrinfo wiring.
T013, T014, T015 need Android TLS integration and evidence. T017 needs fractional
HTTP timeout types and removal of the 30-second clamp. T018 needs TCP/TLS pool
integration and policy review. T019 needs readiness dispatch integration.
T020 needs real send-path integration. T021 and T022 need actual guest connect and
option dispatch. T023 needs method/body call-site integration. T024 needs a
multi-value header representation; changing it affects existing response literals.
T025 needs URL-cache integration. T028 needs BoundedDns call-site integration.
T029 needs transport call sites. T030 needs a real launcher owner, not a new fake
settings screen. T033 needs timer loop driving. T034 needs thread identity/thread
creation. T035 needs run-loop dispatch integration. T036 cannot execute operations.
T037, T040, T041, T042, T043, T044, T047, T048, T052, T056 require review of
object allocation, cloning and dispatch in the actual crate before APIs can reach
guests. T066 and T067 have pointer/weak-ownership semantics to review. T078, T079,
T081, T083, T085, T086, T088, T089, T093, T097 are unwired call-set subsets,
with limitations documented in their logs; their existence is not done evidence.

T102 needs real ViewState ownership and drawing integration. T115/T116 report no
UIScrollView concrete object to operate on. T128 needs image-handling integration.
T129 needs actual asynchronous guest callbacks. T131 needs appearance state and
cross-view clipping/hierarchy ownership. T133, T134, T135, T136, T139 need GL and
object-state integration. T143 and T181 need stable UIScreen state. T147 and T152
need input/clipboard dispatch. T166 has no renderable page control. T178 and T179
need persisted state/dispatch. T183, T185, T186, T189, T193, T197, T202 are
pure routine models until GLES state and dispatch use them. T216 skips dispatch.
T228, T229, T231, T233, T234, T236, T239 and T243 have measured pure code but
sink/session wiring is absent, and their reports explicitly gate some behavior.

T252 needs a decoder call site; SM3 remains missing. T266 lacks authentication
key state. T278 is measurement of existing implementation, not proof of clock
semantics on phone. T279 needs decoder integration. T281, T283, T286 and T289
are independent verification models; the decoder already exists for their covered
operations and they should not duplicate a production implementation. T302 needs
real mapping-table and flush integration. T316 has no allowable symlink path.
T328 is a small candidate that remains unwired. T336 still returns failure for
`dlopen(NULL)` and `dlsym` does not arm `dlerror`. T339 has no container-derived
environment seeding. T352 needs guest protocol declarations imported. T366 has
no ivar object model. T378 needs launcher action/file-share integration. T386
lacks UI and shipped translations. T389 has no JNI exclusion-rect call or UI.
T402 has no rendered failure surface. T416 has current-rate/max-rate semantic gap.
T428 lacks Java/JNI wiring and guest return-key type state. T436 is an isolated
present-mode model. T439 has no Android severity input or guest notification.

### Reported already present / verification instead of new production behavior

T184 (`glBindFramebuffer`) found an existing implementation; source/decoder tests,
not an extra production model, are the usable evidence. T193/RGB565, T281/SADDL,
T283/TBL-TBX, T286/REV64-REV32 and T289/ABS-NEG also duplicate existing decoder
semantics primarily as reference models. Keep as untracked verification artifacts
until their in-crate differential tests are wired; do not add redundant execution
paths to increase module counts.

### Device blocked

T466 and the T452 log explicitly report no device proof. They must not be marked
done. The Galaxy S22 later reappeared, but the downloaded APK cannot be retrieved:
unauthenticated `GET https://api.github.com/repos/sebialex1/iComputer/actions/artifacts/17388563019/zip`
returned HTTP 401. The supplied push-only PAT was not repurposed.

### Rejected/not integrated

There are no complete duplicates of the ten integrated modules among remaining
reports. Invalid Rust was observed in unchecked UI/GL work, notably
`gles/scissor_test.rs` (`px < self.y bool` in the actual working copy). It is
rejected pending source correction and tests. Do not register the whole GL/UI
batch with `mod` lines to expose more broken code.

Unsupported pure-policy/model modules are not rejected because they are mediocre;
they are simply not completed integration and do not meet queue acceptance. They
remain untracked with no runtime claims. No module was deleted or overwritten.

### Unverified poll edit (not part of pushed commits)

The pre-existing `guest_poll_rejects_unmodeled_urgent_events_and_never_fakes_wait_timeouts`
test fails on `57f8e9e` and on `13c32d3`; general CI is red while Android APK
packaging is green. Subsequent local edits to `guest_tcp_readiness.rs` did not
produce an all-green full workspace run (mixed terminal/priority expectations
also regressed). That experimental edit is deliberately NOT staged or pushed.
The exclusive earlier guidance not to reset/overwrite user work means the review
leaves the local edit in place and prohibits silently committing it. No successful
poll correction is claimed.

## Provenance totals

118 `T*.md` agent reports at review time, plus a T452 device log: 119.
Ten reports have integrated modules (T031, T038, T039, T062, T065, T084,
T005, T006, T012, T027). Of those ten, six are partial by the reports' own
limitations. The other 109 report inventories are partial, unverified,
duplicate/already-present, device-blocked, or rejected as detailed above.
A classification `partial` does not claim queue completion.

## CI and APK

* `bf5a7c9`: Android 50681596079 success; CI 50681596047 failure.
* `13c32d3`: Android 50682242327 success; CI 50682242312 failure.
* Final pushed Android APK archive `Wineglass-Android-arm64`: 5,904,559
bytes, artifact ID `17389036226`. Symbols archive exists, 6,362,024 bytes.
* Android `cargo ndk -t arm64-v8a -P 26 check --locked`: pass.
* Workspace-format gate: pass.
* Final desktop workspace run is red in the experimental poll edit; the
Android CI and earlier full runtime crate suite reproduce the base poll failure.
This must be presented honestly as a red general gate, not as a workspace pass.
