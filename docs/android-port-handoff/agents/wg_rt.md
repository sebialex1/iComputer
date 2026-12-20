# wg_rt — wiring runtime/objc decision-layer modules into real call sites

## Scope

The 14 module files below exist in the working tree but no crate root declared them, so none of
them was ever compiled. `cargo test -p wineglass-runtime readlink` on the pristine tree reports
`running 0 tests ... 423 filtered out`, i.e. every module and every test in them was dead code.

| File | Role in the tree |
|---|---|
| `crates/wineglass-runtime/src/stubs/os_msync.rs` | `msync` decision layer, Darwin flag values (`MS_SYNC`=0x10) |
| `crates/wineglass-runtime/src/stubs/os_readlink.rs` | `readlink` buffer/errno decision layer |
| `crates/wineglass-runtime/src/stubs/os_pthread_getspecific.rs` | Darwin TSD slot model (`Tsd`) |
| `crates/wineglass-runtime/src/stubs/os_sem_wait_sem_post.rs` | POSIX semaphore table (`SemTable`) |
| `crates/wineglass-objc/src/conformstoprotocol.rs` | `ProtocolRegistry` + `conformsToProtocol:` rules |
| `crates/wineglass-objc/src/ivar_getoffset.rs` | `Ivar`/`IvarLayout` ivar offset model |
| `crates/wineglass-runtime/src/cpu/isa_*.rs` (8 files) | verification models for MRS/NEON/SM3-SM4/XPAC, differential tests vs the real decoders |

## Files changed

- `crates/wineglass-runtime/src/stubs/os_pthread_getspecific.rs` — removed `Copy` from the `Tsd`
  derive list. The derive was on a struct holding two `BTreeMap`s, so the file did not compile
  (E0204). This is the only reason the module could never have been registered as it stood.
- `docs/android-port-handoff/agents/wg_rt.md` — this log.

No hub file was touched. Every wiring change is an exact patch under "Requested integration".

## Commands run

Harness that compiles the real module files straight out of the working tree (std-only, no
crate dependency), so the tests below run against the actual file bytes:

```
/tmp/wg_rt_probe/src/lib.rs:  #[path = ".../os_msync.rs"] pub mod os_msync;  (×14)
cd /tmp/wg_rt_probe && TMPDIR=/tmp/wg_probe_tmp RUSTFLAGS="--cfg standalone_reference" \
    /tmp/wg-build.sh test --offline
```

`standalone_reference` is the cfg the four NEON models already provide to run their hand-computed
vectors without the crate (`#[cfg(all(test, not(standalone_reference)))] mod differential`).

Baseline that proves the modules were unreachable:

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_rt /tmp/wg-build.sh test \
    -p wineglass-runtime --offline --locked readlink -- --nocapture
running 0 tests
test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 423 filtered out
```

## Test output

```
error[E0204]: the trait `Copy` cannot be implemented for this type
  --> .../os_pthread_getspecific.rs:88:12
   |  pub struct Tsd { slots: BTreeMap<(u64,u32),u64>, destructors: BTreeMap<u32,u64> }
```
(after the fix, all 14 modules, hand-computed vectors included)

```
running 134 tests
test result: ok. 134 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s
```

## Per-module state

"Wired" = a concrete patch below exists; nothing could be applied in this task because every call
site lives in a hub file the brief reserves for the orchestrator. Patches are compile-unchecked
except where noted; the module bodies themselves are compiled and tested (134 tests).

| Module | Status | What real behaviour it now has / what is missing |
|---|---|---|
| `os_msync` | wired (patch B+C) | No `msync` stub existed at all (a call was silently answered `0`). Patch validates against the guest's real mapping table (`GuestMemory::is_mapped`) before returning, so `EINVAL`/`ENOMEM` are now produced from real state. Guest mappings are anonymous RAM, so there is no write-back to perform — the validated `MsyncOp` is logged instead. |
| `os_readlink` | **blocked** | The decision and byte-placing logic is complete and tested (`fill_into` writes the target, truncates, appends no NUL). What is missing is the caller: the runtime has no guest VFS — no path root, no `stat`/`open`/`access` stubs, `std::fs` appears nowhere in `wineglass-runtime/src/stubs/`. A guest path like `/usr/lib/libSystem.B.dylib` has nothing to be resolved against. Inventing a root here would fabricate a filesystem design, so no patch is offered. |
| `os_pthread_getspecific` | wired (patch D) | The live path (`cpu/pthreads.rs:478`) already returns per-thread values, so `pthread_getspecific` was not returning a global. What the module fixes is the key *base*: `available_key` hands out from `1`, and slot 1 is `__TSD_ERRNO` on Darwin, with 2–9 also reserved for libsyscall. Patch moves allocation to `PTHREAD_TSD_START` (10). Full adoption of `Tsd` as the storage is not offered: `Threads::keys` holds a `TlsDestructor` enum that `Tsd`'s `destructors: BTreeMap<u32,u64>` cannot represent, so swapping storage would be a rewrite of the destructor path, not a wiring change. |
| `os_sem_wait_sem_post` | **blocked** | `SemTable` models the full state (count, FIFO waiters, `WaitStep::Blocked`, Darwin errno values). Nothing calls it and nothing can yet: there is no `sem_init`/`sem_wait`/`sem_post`/`sem_trywait` stub anywhere in the tree (`rg '"sem_wait"'` matches only the module's own tests), and `SemTable::wait` returning `Blocked` requires a park hook in the scheduler. Mach semaphores do have one (`cpu/pthreads/mach_semaphore.rs`); POSIX semaphores have no equivalent. Registering the table without the park hook would make `sem_wait` spin or lie about blocking. |
| `conformstoprotocol` | partial (patch E) | The registry becomes real on the objc side: `ObjcRuntime::register_class` populates it, so the answer comes from classes the runtime actually registered (inheritance and protocol incorporation both handled). Blocked half: there is no guest-visible call site. Frameworks' `objc_msgSend` has no `conformsToProtocol:` arm, and resolving `@protocol(P)`'s argument needs a protocol-object→name resolver, which does not exist (`resolve_class_name_from_value` has no protocol sibling). Without it the registry has no reader. |
| `ivar_getoffset` | **blocked** | `IvarLayout` is a real ivar model (alignment, superclass size, offsets), tested. Nothing to wire it to: `ObjcRuntime` stores no ivars — `ClassInfo` has only `methods`/`guest_methods` — there is no `class_addIvar`, no `class_getInstanceVariable`, and no `ivar_getOffset` stub or import anywhere. Wiring needs an ivar declaration path added first. |
| `isa_*` × 8 | wired (patch A) | These are verification models, not implementations: each holds a from-the-spec model, hand-computed vectors, and (in-crate only) a differential test against the real decoder. Their wiring is registration, and their own docs say the differential half only exists inside the crate. Patch A registers all 8 as `#[cfg(test)]` modules, which is what makes 8 real decoders (`exec_neon_int`, `vector_misc`, `vector_widen`, `vector_table`, `exec_system` MRS, SM3/SM4, XPAC) actually checked. Confirmed by reading the decoders: `get_q`/`set_q` are module-private `fn` on `CpuState` and the `vector_*`/`exec_neon_int` methods are `pub(super)`, both reachable from `cpu`'s child modules, so the patches should compile — unverified until applied. |

Wired: 10 of 14 files (8 `isa_*` + `os_msync` + `os_pthread_getspecific`), plus one partial
(`conformstoprotocol`, registry side only). Blocked: `os_readlink`, `os_sem_wait_sem_post`,
`ivar_getoffset`, and the guest-facing half of `conformstoprotocol`.

## Requested integration

### Patch A — `crates/wineglass-runtime/src/cpu.rs`

Insert after `mod tlv;` (line 26):

```rust
// Verification models: hand-computed vectors plus, in-crate only, a differential
// test against the decoder they model. Test-only, because nothing in the exec path
// calls a model — the model is the independent second opinion for it.
#[cfg(test)]
mod isa_mrs_cntvct_el0_monotonicity;
#[cfg(test)]
mod isa_mrs_tpidr_el0_per_thread;
#[cfg(test)]
mod isa_neon_abs_neg_saturation;
#[cfg(test)]
mod isa_neon_rev64_rev32;
#[cfg(test)]
mod isa_neon_saddl_saddl2;
#[cfg(test)]
mod isa_neon_tbl_tbx;
#[cfg(test)]
mod isa_sm3_sm4;
#[cfg(test)]
mod isa_xpac_variants;
```

### Patch B — `crates/wineglass-runtime/src/stubs.rs`, module list

Insert after `mod os_mach_timebase_info;` (line 29):

```rust
mod os_msync;
pub(crate) mod os_pthread_getspecific;
```

(`os_readlink` and `os_sem_wait_sem_post` are deliberately left out: no call site, and registering
them would only add dead-code warnings. Add them with their call sites.)

### Patch C — `crates/wineglass-runtime/src/stubs.rs`, `msync` stub

Insert after `procinfo::install(self);` (line 368):

```rust
        // msync(addr, len, flags). Darwin's flag word, not Linux's (MS_SYNC is
        // 0x10) and Darwin's validation order, both from os_msync. Guest mappings
        // are anonymous RAM, so a validated call has nothing to write back.
        self.register(
            "msync",
            stub_handler(|a: &StubArgs, mem: &mut GuestMemory, _o| {
                let (addr, len, flags) = (a.args[0], a.args[1], a.args[2] as i32);
                match os_msync::plan(addr, len, flags, |start, span| mem.is_mapped(start, span)) {
                    Ok(op) => {
                        eprintln!("{}", op.log_line(addr, len));
                        StubOutcome::Return(0)
                    }
                    Err(reason) => {
                        eprintln!("{}", reason.log_line(addr, len));
                        StubOutcome::ReturnWithErrno {
                            value: (-1i64) as u64,
                            errno: reason.errno() as u32,
                        }
                    }
                }
            }),
        );
```

### Patch D — `crates/wineglass-runtime/src/cpu/pthreads.rs` (two edits)

Line 11, add the module to the existing import:

```rust
use crate::stubs::{os_pthread_getspecific, pthread_attrs, StubOutcome};
```

Lines 241-243, replace `available_key`:

```rust
    fn available_key(&self) -> Option<u64> {
        // Keys are opaque to the guest, and Darwin reserves TSD slots 0..=9 for
        // libsyscall (slot 1 is __TSD_ERRNO), so hand out from the first slot above
        // that range rather than from 1. See stubs::os_pthread_getspecific.
        let first = u64::from(os_pthread_getspecific::PTHREAD_TSD_START);
        (first..=MAX_TLS_KEYS).find(|key| !self.keys.contains_key(key))
    }
```

### Patch E — `crates/wineglass-objc/src/lib.rs` (module declaration + registry population)

0. Register both modules next to the existing `pub mod missing;` (line 5). `pub` items in a `pub
   mod` are reachable, so neither declaration produces a dead-code warning, and the 27 tests in the
   two files start running in-crate:

```rust
pub mod conformstoprotocol;
pub mod ivar_getoffset;
```

1. Struct `ObjcRuntime` (line ~34), add a field after `dispatch_log`:

```rust
    pub protocols: conformstoprotocol::ProtocolRegistry,
```

2. In `new()`, before the `for (name, sup, methods) in [...]` loop (line 40):

```rust
        r.protocols = conformstoprotocol::ProtocolRegistry::new();
```

(The `..Default::default()` in the literal already covers the new field; `ProtocolRegistry`
implements `Default`.)

3. In `register_class` (line 314), after the `self.classes.insert(...)` block closes (line 333):

```rust
        self.protocols.add_class(name, superclass, &[]);
```

4. Two new methods on `impl ObjcRuntime`, after `conforms`-free spot such as line 400
   (next to `has_class`):

```rust
    /// `conformsToProtocol:` from the declarations the runtime actually has:
    /// every class `register_class` saw, plus whatever `add_protocol` recorded.
    pub fn conforms_to_protocol(&self, class: &str, protocol: &str) -> bool {
        self.protocols.conforms_bool(class, protocol)
    }

    /// Record `@interface C <P>`, i.e. `class_addProtocol(C, @protocol(P))`.
    pub fn add_protocol(&mut self, class: &str, protocol: &str) -> bool {
        let _ = self.protocols.declare_protocol(protocol, &[]);
        self.protocols.class_add_protocol(class, protocol)
    }
```

### Not offered, with the reason

- `readlink` stub: needs a guest VFS root, which the runtime does not have (see table).
- POSIX `sem_*` stubs: need a scheduler park hook; `SemTable` is ready to be driven by one.
- `conformsToProtocol:` arm in `wineglass-frameworks/src/lib.rs`: needs a protocol-object→name
  resolver next to `resolve_class_name_from_value`. Once that exists the arm is
  `g.objc.conforms_to_protocol(class, protocol)`.
- `ivar_getOffset`: needs `class_addIvar`/ivar storage in `ObjcRuntime` first.

## Blockers

1. No guest VFS in `wineglass-runtime`: `readlink` cannot produce a target from anything.
2. No POSIX semaphore syscalls and no park hook for a blocking `sem_wait`.
3. No protocol-object name resolution, so `conformsToProtocol:` has no guest-visible caller.
4. `ObjcRuntime` has no ivar model at all, so `ivar_getOffset` has nothing to read.
5. All wirings above are patches only: every call site is in a hub file the brief reserves.

## Exact next step

Apply patches A-E (A is independent and unblocks 8 decoder differential tests immediately), run
`/tmp/wg-build.sh test -p wineglass-runtime --offline --locked isa_` and
`... conforms` / `... msync` to confirm, then pick blocker 1 or 4 from `BLOCKERS.md` — both need a
new subsystem (VFS root, or ivar storage), not a wiring change.
