# block_cache (#6)

## Scope
Measure decoded-instruction cache hit rate and invalidation correctness; add counters + stats fn; benchmark; fix bugs.
Finding: a cache already exists: `memory/code_cache.rs` (32 sets x 2 ways of decoded 4 KiB pages), used by `GuestMemory::instruction`, owned by memory_fastpath (#7). There is no separate per-block cache in cpu.rs.

## Files changed
- NEW crates/wineglass-runtime/src/cpu/block_cache.rs (not yet wired: needs `#[cfg(test)] mod block_cache;` in cpu.rs). Contains `CacheStats` + `hit_rate()`, `WriteThroughCache` (counted candidate with `stats()`), 8 tests/benchmark.
- cpu.rs untouched (a temporary mod line was added and removed again; `git diff cpu.rs` shows only another agent's hunk).

## Commands run
- /tmp/wg-build.sh test -p wineglass-runtime ... : FAILED to compile in-tree, due to other agents' in-progress edits (pthreads.rs `dispatch_job_done`/`dispatch_extra_call` missing, plus wineglass-host sandbox.rs `Kind: Ord` earlier). Not my files.
- Fallback: copied memory.rs + memory/ (shipped code) and block_cache.rs into standalone crate /tmp/bcv (tiny, `cargo test --release`, 4s build) and ran there.

## Test output
test result: ok. 8 passed; 0 failed (standalone harness; NOT run in-tree).

## Invalidation correctness (shipped cache): no bug found
Tests pin: u8/u16/u32/u64/write_bytes stores into a cached word, page-straddling store, move_bytes (small and >256 B snapshot path), scratch release + realloc of same range (fault when unmapped, zero not stale after remap), 200 pages > cache capacity rewritten 3 rounds, 200k random mixed ops vs raw read_u32 (0 mismatches). All mutators (write_small, write_bytes, release_scratch) call `code.invalidate`. There is no mprotect/dlopen path in the runtime (dlopen stub returns "not loaded"); when added, any new write path must call invalidate.

## Measured evidence (desktop x86_64, release, 2M fetches, 64-instr loop, one store to the same page every N fetches)
| store period | shipped misses / hit rate | write-through misses / hit rate |
|---|---|---|
| none | 1 / 1.0000 | 1 / 1.0000 |
| 1000 | 2000 / 0.9990 | 1 / 1.0000 |
| 100 | 20000 / 0.9900 | 1 / 1.0000 |
| 10 | 200000 / 0.9000 | 1 / 1.0000 |
Each shipped miss re-decodes 1024 words. Wall time (single noisy run, ms): period 10: 36.3 vs 15.8; period 100: 14.5 vs 16.3 (no win); period 1000: 21.7 vs 16.4. Win is real only for store-heavy code pages. "after" is a model in block_cache.rs, not yet in the interpreter. Not measured on device.

## Blockers
In-tree build broken by others at time of run. Counters cannot live in memory/code_cache.rs (owned by #7).

## Requested integration
1. cpu.rs: `#[cfg(test)] mod block_cache;`
2. memory/code_cache.rs + memory.rs (owner #7): add `stats: CacheStats {hits,misses,invalidations}` to CodeCache (count in get/fill/invalidate only when a tag matches), expose `GuestMemory::code_cache_stats()`.
3. Optional efficiency: replace `self.code.invalidate(addr/PAGE_SIZE)` in write_small/write_bytes with a patch of the touched words after the copy (see `WriteThroughCache::after_write`); keep full invalidate in release_scratch. Only worthwhile if guests store into code pages (JIT-style, literal pools); no evidence yet that real guests do, so low priority.

## Exact next step
Orchestrator: apply 1, rerun `/tmp/wg-build.sh test -p wineglass-runtime --offline --locked block_cache -- --nocapture` once the tree compiles; then decide on 2/3 with #7.
