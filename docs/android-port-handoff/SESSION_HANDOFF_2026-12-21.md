# Session handoff — 2026-12-21 (wiring wave)

Branch `android-port`. Pushed HEAD still `281745f`. Local HEAD `6c1d71b` + uncommitted work below.
No push, no workflows run (per instruction). Local checkout is source of truth.

## Verified this session (cargo test, -p wineglass-frameworks)

- Baseline before changes: 753 passed, 0 failed.
- After registering NSByteCountFormatter / NSDateFormatter / NSNumberFormatter / NSRegularExpression:
  795 passed, 15 failed (10 NSDateFormatter + 2 NSTimer in flight, plus others being fixed by agents).

## Integrated by orchestrator (hub + module edits, in worktree)

- `lib.rs`: mod + class/instance hooks for `foundation_nsbytecountformatter`,
  `foundation_nsdateformatter`, `foundation_nsnumberformatter`, `foundation_nsregularexpression`
  (regex uses `&a.args` legacy signature adapter); `number_formatters` state field;
  `nsoperationqueue` call site updated to the new 5-arg signature.
- `gles.rs`: `mod scissor_test; mod texture_filter_modes;`; `glScissor` now validates through
  `scissor_test::validate`; `glTexParameteri` validates filters through `texture_filter_modes::write`
  (illegal enum now GL_INVALID_ENUM).
- `gles/texels.rs`: RGB565 decode now calls `texture_upload_rgb565::decode_word` (bit-identical).
- `gles/framebuffers.rs`: `glRenderbufferStorage` gated by `renderbuffer_storage::format` /
  `MAX_SIZE` (behaviour-preserving).
- `wineglass-runtime/src/cpu.rs`: 8 `#[cfg(test)]` isa_* verification models (differential tests).
- `wineglass-runtime/src/stubs.rs`: `os_msync` + `os_pthread_getspecific` modules; `msync` stub
  validating via `GuestMemory::is_mapped`.
- `wineglass-runtime/src/cpu/pthreads.rs`: pthread key allocation starts at `PTHREAD_TSD_START`
  (avoids clashing with `__TSD_ERRNO`).
- `wineglass-objc/src/lib.rs`: `conformstoprotocol` + `ivar_getoffset` modules; `ProtocolRegistry`
  populated from `register_class`; `conforms_to_protocol` / `add_protocol` methods.

All the above are compile-verified only where a build has run; the runtime/objc batch and gles
batch still need one full `cargo test -p ...` gate before being committed. Do not claim them green
until that run is recorded.

## Rejected with reason

- `posix_sandbox_io.rs`: duplicates `posix_bundle_io` on 16 syscalls (open/read/stat/close/...)
  with a second fd model. Wiring wholesale would collide with the tested bundle IO path. Do not
  register without reconciling the fd tables first.

## Agent work in flight (logs under docs/android-port-handoff/agents/)

wg_bytecount (DONE 5/0), wg_numfmt (DONE 15/0), wg_gles (patches applied), wg_rt (patches applied;
4 blocked: readlink no VFS, sem_wait no park hook, ivar_getOffset no ivar model, conformsToProtocol
no protocol-object resolver), wg_datefmt, wg_xml_timer, wg_blockop, wg_uimisc (editing lib.rs
region — must make crate compile), wg_uiscroll, wg_audio, wg_net, wg_jni, wg_found.

Every agent appends one row per finished module to `WIRED_LEDGER.md` (flock-serialised).

## Next commands

1. `cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/orchestrator /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked`
2. Then `-p wineglass-runtime`, `-p wineglass-objc`, `-p wineglass-host` in turn.
3. `cargo fmt --all`, commit logical batches locally, update STATUS/EVIDENCE/WIRED_LEDGER.
4. Do not push, do not run workflows.
