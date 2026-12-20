# wg_gles — wiring GLES helper modules into real GL context paths

## Scope

Make each of the eleven pure helper modules under `crates/wineglass-frameworks/src/gles/`
actually used by the `gles::Context` dispatch paths instead of sitting as dead files:
`scissor_test`, `glpolygonoffset`, `glreadpixels_depth`, `gldrawarrays_instancing`,
`framebuffer_completeness`, `framebuffers_gpu_pending`, `renderbuffer_storage`,
`semantic_neutral`, `shader_diagnostics`, `texture_filter_modes`, `texture_upload_rgb565`.

Ownership constraint: every dispatch path that would call these modules lives in files owned by
another stream (`gles.rs`, `gles/framebuffers.rs`, `gles/texels.rs`, `gles/pipeline.rs` — stream
`gles_present_audit`, SUBAGENTS.md row 10). I own only the eleven module files plus this log, and the
task forbids editing `gles.rs`. So the deliverable is: verified evidence of which modules already
have real call sites, and exact, type-checked integration patches for the rest, under
**Requested integration**.

**Files changed in the working tree: none.** All eleven modules already exist; wiring is the
orchestrator-owned integration step. No module file needed modification, so I left them untouched.

## Status of the eleven modules

| module | real call site today | outcome |
|---|---|---|
| `semantic_neutral` | `gles/pipeline.rs:145` `semantic_neutral::prove(fs)?` | already wired |
| `shader_diagnostics` | `gles/pipeline.rs:222` `shader_diagnostics::log(...)` | already wired |
| `framebuffers_gpu_pending` | `gles/framebuffers.rs` 12 call sites (`queue`, `flush`, `produce_resident`, …) | already wired |
| `scissor_test` | none | patch below (gles.rs `glScissor`) |
| `texture_filter_modes` | none | patch below (gles.rs `glTexParameteri`) |
| `texture_upload_rgb565` | none | patch below (gles/texels.rs RGB565 decode) |
| `framebuffer_completeness` | none | patch below (gles/framebuffers.rs `Framebuffer::status`) |
| `renderbuffer_storage` | none | patch below (gles/framebuffers.rs `glRenderbufferStorage`) |
| `glpolygonoffset` | none, no Context path | skipped — see Blockers |
| `glreadpixels_depth` | none, no Context path | skipped — see Blockers |
| `gldrawarrays_instancing` | none, no Context path | skipped — see Blockers |

Evidence for the three already-wired modules:

```
gles/pipeline.rs:3:#[path = "semantic_neutral.rs"]
gles/pipeline.rs:145:    let proof = semantic_neutral::prove(fs)?;
gles/pipeline.rs:222:        shader_diagnostics::log(
gles/framebuffers.rs:178:#[path = "framebuffers_gpu_pending.rs"]
gles/framebuffers.rs:313:        if gpu_pending::enabled()
gles/framebuffers.rs:285:            gpu_pending::flush(image);
```

They use `#[path = "..."] mod x;` inside the consuming file rather than a `mod` line in `gles.rs`.
The patches below follow the same convention where the consumer is `gles/framebuffers.rs` or
`gles/texels.rs`, and add a `mod` line in `gles.rs` only for the two modules `gles.rs` itself calls.

## Commands run

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_gles /tmp/wg-build.sh test \
  -p wineglass-frameworks --offline --locked gles -- --nocapture
```

## Test output (baseline, unpatched tree)

```
test gles::window_drawable::tests::native_scale_changes_only_the_physical_extent ... ok
test gles::offscreen::tests::full_linear_quad_matches_reference_triangles_with_scissor_and_blend ... ok

test result: ok. 62 passed; 0 failed; 2 ignored; 0 measured; 750 filtered out; finished in 2.87s
```

The three already-wired modules' own tests are part of that run; the eight unwired modules are not
compiled at all today (no `mod` declaration references them), which is exactly the dead-file problem.

## Verification of the patches below (what is and is not proven)

Because `gles.rs` and the other consumer files are not mine, I did not apply the patches, so I
cannot claim an integration build. What I did verify is that the exact expressions the patches add
type-check against the real module APIs, using a standalone `rustc` harness in
`/tmp/wg-gles-check/` that `#[path]`-includes the real module files:

- `harness.rs`: the `glScissor`, `glTexParameteri` and renderbuffer-gate bodies compile against the
  real `scissor_test`, `texture_filter_modes`, `renderbuffer_storage` (`rustc --edition 2021
  --emit=metadata`, no errors, dead-code warnings only). It also caught a real inference issue: the
  proposed `glScissor` body needs `let rect: [i32; 4]`, because the original relied on
  `ctx.scissor = Some(rect)` to infer the array length. The patch carries that annotation.
- `harness2.rs`: the `Framebuffer::status` replacement and the `texels` RGB565 arm compile against
  the real `framebuffer_completeness` / `texture_upload_rgb565` plus stubs whose field shapes match
  the real `Renderbuffer` / `TextureImage` / `Attachment` (`image.format: u32`, `image.size:
  [u32; 2]`, `image.internal: u32`, `image.pixels.size: [usize; 2]`).

Not proven: the real integration compile, because it requires editing another stream's files. The
orchestrator must run the targeted test command after applying.

## Requested integration

Apply in this order; each block is exactly replaceable text from the current working tree.

### 1. `scissor_test` → `glScissor` (gles.rs)

Add to the `mod` list at the top of `crates/wineglass-frameworks/src/gles.rs`, after `mod present_log;`:

```rust
mod scissor_test;
```

Replace in the `install()` match (currently lines 498-505):

```rust
                    "glScissor" => {
                        let rect = std::array::from_fn(|i| arg[i] as i32);
                        if rect[2] < 0 || rect[3] < 0 {
                            ctx.fail(0x501);
                        } else {
                            ctx.scissor = Some(rect);
                        }
                    }
```

with:

```rust
                    "glScissor" => {
                        // GLES 2.0: a negative width or height is
                        // GL_INVALID_VALUE and leaves the stored box unchanged.
                        let rect: [i32; 4] = std::array::from_fn(|i| arg[i] as i32);
                        match scissor_test::validate(rect[0], rect[1], rect[2], rect[3]) {
                            Ok(box_) => {
                                ctx.scissor = Some([box_.x, box_.y, box_.width, box_.height]);
                            }
                            Err(code) => ctx.fail(code),
                        }
                    }
```

Same guest-visible behaviour as today (identical error code and stored box), but the validation
decision now comes from `scissor_test::validate`.

### 2. `texture_filter_modes` → `glTexParameteri` (gles.rs)

Add after `mod scissor_test;`:

```rust
mod texture_filter_modes;
```

Replace (currently lines 429-432):

```rust
                    "glTexParameteri" => {
                        let id = ctx.texture_units.get(&ctx.active).copied().unwrap_or(0);
                        ctx.parameters.insert((id, arg[1]), arg[2]);
                    }
```

with:

```rust
                    "glTexParameteri" => {
                        let id = ctx.texture_units.get(&ctx.active).copied().unwrap_or(0);
                        let current = texture_filter_modes::filters_from_params(
                            ctx.parameters
                                .get(&(id, texture_filter_modes::TEXTURE_MIN_FILTER))
                                .copied(),
                            ctx.parameters
                                .get(&(id, texture_filter_modes::TEXTURE_MAG_FILTER))
                                .copied(),
                        );
                        match texture_filter_modes::write(current, arg[1], arg[2]) {
                            texture_filter_modes::Write::Accepted(filters) => {
                                ctx.parameters.insert((id, arg[1]), filters.value_for(arg[1]));
                            }
                            texture_filter_modes::Write::InvalidEnum => ctx.fail(0x500),
                            texture_filter_modes::Write::NotAFilter => {
                                ctx.parameters.insert((id, arg[1]), arg[2]);
                            }
                        }
                    }
```

Legal writes store the same enum as before. Behaviour change, deliberate and spec-correct: an
illegal filter enum now raises `GL_INVALID_ENUM` instead of being stored and silently ignored at
sample time. Filtering itself (using `sampling` / `degraded_sampling`) is not wired, because the
offscreen sampler lives in `gles/offscreen.rs` — a separate follow-up, not claimed here.

### 3. `texture_upload_rgb565` → RGB565 decode (gles/texels.rs)

Add near the top of `crates/wineglass-frameworks/src/gles/texels.rs`, before `#[derive(Clone, Copy,
PartialEq, Eq)] pub(super) enum Encoding`:

```rust
#[path = "texture_upload_rgb565.rs"]
mod texture_upload_rgb565;
```

`#[path]` on a `mod` inside `texels.rs` resolves relative to `gles/`, matching how `pipeline.rs`
declares `semantic_neutral`. Then replace in `Encoding::append` (currently lines 101-106):

```rust
                        Rgb565 => [
                            unorm(v >> 11, 31),
                            unorm(v >> 5 & 63, 63),
                            unorm(v & 31, 31),
                            255,
                        ],
```

with:

```rust
                        Rgb565 => texture_upload_rgb565::decode_word(v),
```

`decode_word` is `pub(super)` inside a module that is a child of `gles`, so it is visible from the
sibling `texels` module. The two formulas are provably equal (`(n*255 + max/2)/max` versus
`(n*510 + max)/(2*max)` are the same floor expression for these widths), so RGB565 uploads keep
bit-identical output; the shipping decoder now comes from the module instead of a duplicate.

### 4. `renderbuffer_storage` → `glRenderbufferStorage` (gles/framebuffers.rs)

Add near the top of `crates/wineglass-frameworks/src/gles/framebuffers.rs`:

```rust
#[path = "renderbuffer_storage.rs"]
mod renderbuffer_storage;
```

Replace (currently lines 566-575):

```rust
        "glRenderbufferStorage" => {
            target(a, RENDERBUFFER)?;
            let store = state.renderbuffers.get(bound_rb).ok_or(OP)?;
            let id = {
                let mut store = store.lock().unwrap();
                store.allocate(b as u32, c as i32, d as i32)?;
                store.id
            };
            ctx.forget_window_renderbuffer(id);
        }
```

with:

```rust
        "glRenderbufferStorage" => {
            target(a, RENDERBUFFER)?;
            // The renderbuffer-storage module owns the format and extent rules;
            // Renderbuffer::allocate applies the same ones, so this gate is the
            // single place the decision is made before storage is charged.
            if renderbuffer_storage::format(b as u32).is_none() {
                return Err(renderbuffer_storage::INVALID_ENUM);
            }
            if c as i32 < 0
                || d as i32 < 0
                || c as i32 > renderbuffer_storage::MAX_SIZE
                || d as i32 > renderbuffer_storage::MAX_SIZE
            {
                return Err(renderbuffer_storage::INVALID_VALUE);
            }
            let store = state.renderbuffers.get(bound_rb).ok_or(OP)?;
            let id = {
                let mut store = store.lock().unwrap();
                store.allocate(b as u32, c as i32, d as i32)?;
                store.id
            };
            ctx.forget_window_renderbuffer(id);
        }
```

`renderbuffer_storage::format` returns `None` for exactly the same five formats that
`framebuffers::format_info` rejects, and `MAX_SIZE` is the same 4096, so this is behaviour-preserving
and the guest gets the same errors as before. Full replacement of `Renderbuffer` with
`renderbuffer_storage::Storage` is not proposed: it would rewrite the struct, its budget accounting,
`size_for_slot`, `pending_renderbuffer`, `parameter` and every attachment accessor in a file I do not
own — a rewrite rather than a wiring, and not one to land blind.

### 5. `framebuffer_completeness` → `Framebuffer::status` (gles/framebuffers.rs)

Add after the `renderbuffer_storage` module line:

```rust
#[path = "framebuffer_completeness.rs"]
mod framebuffer_completeness;
```

Replace the whole `fn status` of `impl Framebuffer` (currently lines 228-259, from
`    fn status(&self, window_color_size: Option<[u32; 2]>) -> u32 {` through its closing `    }`
just before `    fn pending_renderbuffer`) with:

```rust
    fn status(&self, window_color_size: Option<[u32; 2]>) -> u32 {
        use framebuffer_completeness::{Attachments, Format, Image, Slot, Source};
        // Describe each attachment point for the completeness decision: a
        // format that is not renderable for its slot, a deleted object, or a
        // texture without a level-zero image is a broken attachment.
        let slot = |index: usize| match &self.attachments[index] {
            None => Slot::Empty,
            Some(Attachment::Renderbuffer(image)) => {
                let image = image.lock().unwrap();
                let format = Format::from_gl(image.format);
                let renderable = match index {
                    0 => format.color_renderable(),
                    1 => format.depth_renderable(),
                    _ => format.stencil_renderable(),
                };
                if !renderable {
                    return Slot::Broken;
                }
                Slot::Ready(Image {
                    source: Source::Renderbuffer,
                    format,
                    size: image.size,
                })
            }
            Some(Attachment::Texture(texture)) => {
                let texture = texture.lock().unwrap();
                let Some(image) = texture.as_ref() else {
                    return Slot::Broken;
                };
                if index != 0 || !matches!(image.internal, 0x1907 | 0x1908) {
                    return Slot::Broken;
                }
                match (
                    u32::try_from(image.pixels.size[0]),
                    u32::try_from(image.pixels.size[1]),
                ) {
                    (Ok(width), Ok(height)) => Slot::Ready(Image {
                        source: Source::Texture,
                        format: Format::from_gl(image.internal),
                        size: [width, height],
                    }),
                    _ => Slot::Broken,
                }
            }
        };
        let attachments = Attachments {
            color: slot(0),
            depth: slot(1),
            stencil: slot(2),
        };
        framebuffer_completeness::status(&attachments, window_color_size).constant()
    }
```

Behaviour: same status for every case the existing tests cover (zero-size image, missing attachment,
size mismatch, colour renderbuffer without a window and with no offscreen renderer → `UNSUPPORTED`).
One deliberate difference, documented in the module itself: a depth or stencil attachment alongside a
renderable colour attachment now reports `FRAMEBUFFER_COMPLETE` instead of `UNSUPPORTED`, because the
offscreen renderer ignores depth and stencil and the default framebuffer is treated the same way. If
that is not wanted, apply 1, 2, 3, 4 only; this block is independent of the others.

### Not requested: duplicated constants

`framebuffers.rs` keeps its own `COMPLETE` / `INCOMPLETE_ATTACHMENT` / … constants. They are still
used by other code in that file, so I did not ask for them to be replaced.

## Blockers

1. `glpolygonoffset` — no Context path exists. `glPolygonOffset` is registered only as a
   `Return(0)` no-op from `matrix_defaults::NOOP_C_SYMBOLS`; `gles::Context` has no polygon-offset
   field, `glGetFloatv(GL_POLYGON_OFFSET_FACTOR|UNITS)` is not handled, and the rasteriser does not
   apply a depth offset. Wiring it means adding state, a query arm and offset application in the draw
   path — none of which are my files, and the draw path is not mine to change. Skipped.
2. `glreadpixels_depth` — no `glReadPixels` handler is registered anywhere in the crate (the only
   mention is a perf probe for `_glReadPixels` in `wineglass-runtime/src/cpu/performance.rs:254`).
   There is no depth readback path to call it from. Skipped.
3. `gldrawarrays_instancing` — no `glDrawArraysInstanced` entry point is registered, and no vertex
   attribute carries a divisor, so there is no instanced draw path. Skipped; the module's own header
   already records this as its reason for existing.
4. I could not compile-verify the patches end to end, because that requires editing `gles.rs`,
   `gles/framebuffers.rs` and `gles/texels.rs`, which belong to stream `gles_present_audit`. Verified
   only by the standalone `rustc` harnesses described above plus the unchanged-tree test run.

## Exact next step

Orchestrator: apply blocks 1-5, then run
`cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_gles /tmp/wg-build.sh test -p
wineglass-frameworks --offline --locked gles -- --nocapture` and confirm 62 tests still pass (plus
the newly compiled module tests). If block 5's depth/stencil verdict change is unwanted, drop block 5.
