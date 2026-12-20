# libc_printf_math (#24)

## Scope
Exact printf-family formatting and libm coverage. Existing state: `format_guest` in stubs.rs is minimal (%f/%e via Rust formatting, %g = `{}`, no %a/%o, no hh/h widths, %p without width, fprintf read variadics from slot 1 instead of 0 -> skipped first arg); vsnprintf/vfprintf ok. libm: only sin/cos/pow/log/fmod/exp, f variants, trunc/fabs, ldexp/frexp; no floor/ceil/round/sqrt/hypot/lround/nan/modf/fmin/fmax/etc as stubs.

## Files changed (all owned)
- stubs/printf.rs (new): pure `format_c` (flags - + space # 0, width/precision incl `*`, hh h l ll z j t q L, d i u o x X c s(ls) p e E f F g G a A, "(null)", inf/nan, exact %g/%e/%a) + stubs printf, vprintf, fprintf, vfprintf, dprintf, snprintf, vsnprintf, sprintf, vsprintf, asprintf, vasprintf. Apple ABI: varargs = 8-byte stack slots from SP; va_list = pointer to slots. snprintf returns untruncated length.
- stubs/math_extra.rs (new): floor ceil round trunc sqrt cbrt fabs rint nearbyint exp exp2 expm1 log log2 log10 log1p sin cos tan asin acos atan sinh cosh tanh asinh acosh atanh exp10 pow atan2 hypot fmod copysign fmin fmax fdim remainder fma (+ f variants), lround llround lrint llrint (+f), nan nanf, modf modff, __isnand/__isnanf/isinf/isfinite/signbit/__fpclassify helpers, __sincos_stret, __sincosf_stret. Saturating lround, NaN->0.
- stubs/stdio_extra.rs: only added two `#[path]` mod declarations (so no stubs.rs edit needed for tests).

## Commands / test output
`/tmp/wg-build.sh test -p wineglass-runtime --offline --locked --lib stubs::stdio_extra`
-> `test result: ok. 11 passed; 0 failed` (printf: integers, pointers/chars/strings, fixed/exp, %g, %a, wide; math: rounding, f32 regs, int returns, modf/sincos). Desktop-tested only; not device-tested.

## Blockers
Shared tree transiently failed to build from other agents' edits (pthreads dispatch, procinfo/sysinfo); retried until green. Old stubs.rs printf/snprintf handlers still exist and are registered AFTER stdio_extra::install, so they win until integrated.

## Requested integration
In stubs.rs `install_builtins`, AFTER the existing printf/snprintf/vsnprintf/sprintf registrations and the scalar math loop (e.g. right after `strdup::install(self, heap.clone());` at ~line 1149 is too early for printf - put it at the very end of install_builtins, where `heap` is in scope or clone it):
```rust
stdio_extra::printf::install(self, heap.clone());
stdio_extra::math_extra::install(self);
```
(`heap` is the Arc<Mutex<HeapState>> created near line 1147; if the end of the function is out of its scope, place both lines right after the last printf/math registration inside that scope.) Then old `format_guest` users can be deleted. Also stdio_extra's old fprintf/vfprintf are overridden by this when installed later; remove them in a follow-up.

## Exact next step
Orchestrator applies the two lines; then run `stubs::` tests. Follow-up: %n, %lc multibyte, long double (arm64 == double already), errno-free libm confirmed per Darwin.
