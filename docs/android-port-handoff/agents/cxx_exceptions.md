# cxx_exceptions (#27)

## Scope
Finding: the runtime has NO C++ exception support. `rg "__cxa_|_Unwind|gxx_personality"` only hits `__cxa_guard_*` (stubs/libcxx.rs) and `__cxa_atexit` (frameworks lib.rs). `___cxa_allocate_exception`, `___cxa_throw`, `___cxa_begin/end_catch`, `___gxx_personality_v0`, `_Unwind_*` are unresolved imports.
Implemented (feasible, pure): parsers in `stubs/unwind.rs` - ULEB/SLEB, ARM64 `__unwind_info` (v1; regular + compressed second-level pages, common/page encodings, personality slots, LSDA index, ARM64 encoding decode), Itanium LSDA header, call-site table, action-chain record decode.
Not implemented (large): `__eh_frame` CIE/FDE + CFI interpreter (needed for DWARF-mode encodings and for frame-based restore), pcrel/indirect encoded pointers (type table, personality), and the stubs themselves. A real unwinder needs: two-phase walk (search then cleanup) using frame-pointer chains (FRAME mode: x29/x30 pairs, saved-reg pairs per encoding) or frameless stack size, calling the guest personality routine with a guest-side `_Unwind_Context`, and `_Unwind_SetGR/SetIP` + resume at the landing pad by rewriting CPU registers from a stub (`_Unwind_Resume`/RaiseException do not return normally). That requires CPU-backend register restore from a stub outcome; estimate several days. Also needs `__cxa_allocate_exception`/`__cxa_throw` (guest heap alloc, header with type_info/dtor), caught-exception stack for begin/end_catch, `std::terminate` on failure.

## Files changed
- crates/wineglass-runtime/src/stubs/unwind.rs (new, ~400 lines incl. 6 tests)

## Commands run
`rustc --edition 2021 --test stubs/unwind.rs` standalone (module has no deps; avoided cargo to spare the shared machine). Not yet compiled inside the crate.

## Test output
running 6 tests ... test result: ok. 6 passed; 0 failed

## Measured evidence
Desktop standalone tests only; nothing device-tested. Fixtures are hand-built bytes, not from a real Mach-O.

## Blockers
Stub registration for exceptions needs CPU register-rewrite support (owner of CPU backend) and `__eh_frame` parser.

## Requested integration
In crates/wineglass-runtime/src/stubs.rs add `mod unwind;` next to `mod strdup;`. (It is `#![allow(dead_code)]`, so nothing else is needed; run `/tmp/wg-build.sh cargo test -p wineglass-runtime --offline --locked unwind` to confirm.)

## Exact next step
Add `__eh_frame` CFI parser (unwind_eh_frame.rs) + `__cxa_allocate_exception/free_exception` and `__cxa_begin/end_catch` bookkeeping stubs, then design the CPU resume-at-landing-pad hook with the CPU owner.
