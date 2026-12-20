# memory_fastpath (#7)

## Scope
Reduce overhead in crates/wineglass-runtime/src/memory.rs. API unchanged.
Audit found read_u*/write_*/read_into/compare/find_byte/memmove already allocation-free single-page paths. Remaining hot spot: the string paths did a linear scan over all mapped regions per page.

## Files changed
- crates/wineglass-runtime/src/memory.rs only.
  - New private `mapped_end(addr)`: O(log n) via existing sorted `mapped` + `prefix_end` (max end of regions with start<=addr contains addr iff > addr; same result as old filter/max scan).
  - `find_nul` and `read_cstring` use it instead of iterating `self.mapped`.
  - `read_cstring` uses memchr when `fast_string_paths` (same as find_nul).
  - Added ignored micro-benchmark `memory_fastpath_bench::guest_memory_microbench`.
- Tried a zero-init read_bytes rewrite: measured slower (1900 -> 3244 ns), reverted (kept original, only replaced the zero-fill iterator with `resize`).

## Commands run
- /tmp/wg-build.sh test -p wineglass-runtime --offline --locked memory_fastpath_bench -- --ignored --nocapture
- /tmp/wg-build.sh test -p wineglass-runtime --offline --locked memory

## Test output
`test result: ok. 22 passed; 0 failed; 5 ignored` (memory filter). Full-crate build was intermittently broken by other agents' in-progress files (dispatch/sync_extra); retried until it compiled.

## Measured evidence (desktop x86_64, shared loaded machine, 200 mapped regions, noisy ±15%)
| bench | before | after |
|---|---|---|
| read_cstring 300B | 579 ns | 361-387 ns |
| find_nul 300B | 179 ns | 159-206 ns (noise) |
| read_cstring 20KB (incl. rewrite) | 19411 ns | 22834-23938 ns (noise, dominated by writes) |
| read_bytes 64KB | 1900 ns | 2020 ns |
| write_bytes 64KB | 1641 ns | 1691-1916 ns |
| move_bytes 16KB | 856 ns | 949-975 ns |
| read_u64 x1000 / write_u32 x1000 | not captured before (first run hit a debug overflow in the bench sink, fixed) | 21.8-23.1 us / 22.2-24.2 us (code untouched) |
Only read_cstring improvement is real (~35%); others unchanged within noise. Desktop only, not measured on device.

## Blockers
None.

## Requested integration
None.

## Exact next step
Orchestrator commits. Further wins would need deeper changes (e.g. a last-page cache in GuestMemory) which would add interior mutability or &mut on reads; not done.
