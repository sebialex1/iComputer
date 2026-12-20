# wg_audio — wire the audio modules into real sink/session paths

## Scope

Owned files only: the eight `crates/wineglass-frameworks/src/audio_*.rs` modules
listed below. Goal: every module reachable from a real guest/host audio call
path, with real semantics and no fake controls. Call sites live in
`lib.rs`, `audio_session.rs`, `audio_bridge.rs`, `audio_queue_api.rs` — files I do
not own, so those edits are delivered as the exact patch under **Requested
integration**. I did not touch `lib.rs` or any shared hub.

## Per-module status

| module | status | real path it runs on | note |
| --- | --- | --- | --- |
| `audio_audio_volume_control` | wired (patch) | `AudioBridge::finish` gain stage + `-[AVAudioSession outputVolume]` getter/setter | getter reads the output stage's read-only user volume; a guest write is refused and ranked-logged (documented read-only property) |
| `audio_mute_switch_behaviour` | wired (patch) | `AudioBridge::finish` silence stage; `isOutputMuted`/`setOutputMuted:`; category sync from `setCategory:error:` | switch state stays `Unknown` (no host source) so output is never guessed silent; one gate line logged |
| `audio_audio_latency_reporting` | wired (patch) | `-[AVAudioSession inputLatency]`/`outputLatency` | output latency is the AAudio stream's measured `latency_ms()`; when nothing measured it reports 0 with a ranked reason instead of a constant |
| `audio_audiounit_render_callback` | wired (patch) | `AudioBridge::prepare_next` / `finish` / `start` / `stop` | per-callback deadline, xrun, jitter, cost, depth counters; one report line at stream stop |
| `audio_audioqueue_buffer_refill` | wired (patch, partial) | `audio_queue_api::step` render attempt | render attempts feed xruns/starvation/depth; refill-latency and enqueue counters need a per-buffer arrival site (see Blockers) |
| `audio_openal_buffer_queue` | wired (patch) | `audio_openal_buffer_queue::guest::install` for the `al*` C entry points | full queue/source model already implemented; needed registration plus the `FrameworkState::al` state field |
| `audio_audio_recording_refusal_path` | wired (patch) | `+[AVAudioApplication …]` class dispatch, `AVAudioSession`/`AVAudioRecorder` instance dispatch | refusal path already implemented; needs the two dispatch insertions |
| `audio_sample_rate_conversion` | blocked | none | no sink path needs conversion: AAudio opens at the guest ring's own rate (see Blockers) |

7 of 8 modules are wired through the patch below; 1 is a documented blocker.

## Files changed

- `crates/wineglass-frameworks/src/audio_audio_volume_control.rs` — added
  `OutputStage` (gain + read-only system volume + ranked refusal log) and the
  `session_output_volume` / `session_set_output_volume` entry points, all under
  `#[cfg(not(wg_standalone_core))]`.
- `crates/wineglass-frameworks/src/audio_mute_switch_behaviour.rs` — added
  `session_is_output_muted`, `session_set_output_muted`, `session_set_category`,
  `session_gate_line`.
- `crates/wineglass-frameworks/src/audio_audio_latency_reporting.rs` — added the
  session `model()` (route + real host measurement) and
  `session_input_latency` / `session_output_latency`.
- `crates/wineglass-frameworks/src/audio_openal_buffer_queue.rs` — `mod guest` →
  `pub(crate) mod guest` so the installer is reachable from `lib.rs`.
- The four files that carry `#[cfg(not(wg_standalone_core))]` items
  (`audio_audio_volume_control`, `audio_mute_switch_behaviour`,
  `audio_audio_latency_reporting`, `audio_openal_buffer_queue`) also open with
  `#![allow(unexpected_cfgs)]`, so the harness cfg does not raise `unexpected_cfgs`
  warnings once the modules are registered in the crate build.
- No other file touched. No git operations.

The integration additions are cfg-gated on `not(wg_standalone_core)`, so each
module still compiles and tests on its own with `--cfg wg_standalone_core`.

## Commands run

Standalone core harness (the modules have no crate deps in the standalone build):

```
# files whose crate-root build is valid directly
rustc --edition 2021 --test --cfg wg_standalone_core <file>.rs
# files using pub(super)/use super::* need a module wrapper; inner docs downgraded
sed 's|^//!|//|' <file>.rs > /tmp/wga/<file>.rs
printf 'mod m { include!("/tmp/wga/<file>.rs"); }\n' > shim.rs
rustc --edition 2021 --test --cfg wg_standalone_core shim.rs
```

Crate build (the task's command; see Test output for what it hit):

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_audio \
  /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked audio -- --nocapture
```

## Test output

Standalone core tests, all green (65 tests):

```
audio_audio_latency_reporting: test result: ok. 8 passed; 0 failed
audio_audioqueue_buffer_refill: test result: ok. 6 passed; 0 failed
audio_audio_volume_control: test result: ok. 11 passed; 0 failed
audio_mute_switch_behaviour: test result: ok. 11 passed; 0 failed
audio_audiounit_render_callback: test result: ok. 4 passed; 0 failed
audio_sample_rate_conversion: test result: ok. 10 passed; 0 failed
audio_openal_buffer_queue: test result: ok. 15 passed; 0 failed
```

Re-run after the `#![allow(unexpected_cfgs)]` additions, straight with `rustc`
(no cargo, no build lock): same seven suites, same 65 passing tests.

The crate-wide `cargo test -p wineglass-frameworks ... audio` run could not reach
my modules and did not complete: the shared working tree currently fails to
compile in files owned by other in-flight agents, e.g.

```
error[E0283]: type annotations needed
   --> crates/wineglass-frameworks/src/uikit_uisegmentedcontrol.rs:605:50
error: could not compile `wineglass-frameworks` (lib) due to 15 previous errors
```

None of those errors are in an audio file. My modules are also not registered in
`lib.rs` yet, so no in-tree test can see them until the patch below is applied —
same situation as the earlier standalone-module logs (e.g. `T036.md`).

## Patch type-check

I copied the crate to a scratch tree (`/tmp/wsa`, sources only, `Cargo.lock`
included) and applied the whole "Requested integration" patch there, then ran a
single `cargo check` on that copy — under the same build lock, once, before the
cargo freeze. Every patch anchor matched exactly and the only errors reported in
the audio files were nine `E0433`s in `audio_session.rs`: sibling modules
referenced by bare name (`audio_audio_volume_control::…`) do not resolve from
inside `audio_session`. The patch now uses `crate::audio_audio_volume_control::…`,
`crate::audio_audio_latency_reporting::…` and
`crate::audio_mute_switch_behaviour::…` in those arms. The remaining diagnostics
at my `#[cfg(not(wg_standalone_core))]` lines were `unexpected_cfgs` warnings, so
each of the four files now opens with
`#![allow(unexpected_cfgs)]` (the cfg is a `rustc --cfg`, not a Cargo feature).

The corrected patch has not been re-compiled: cargo was frozen after that single
check, so this is a static fix to a known, precisely located error rather than a
re-verified build. Treat the patch as "one error class fixed, unverified since".

## Measured evidence

- 65/65 standalone unit tests pass across the seven implemented modules; the
  numbers they assert are the modules' own (xrun counts, starvation windows,
  refill latency, SNR, exact output frame counts) — see each module's tests.
- Nothing measured on device. No APK contains this code; the installed APK is an
  older CI build. State honestly: compile-checked standalone, crate build
  currently broken by unrelated files, desktop/device untested.

## Blockers

1. `audio_sample_rate_conversion` has no caller to wire. The one real sink,
   `wineglass-host/src/audio_aaudio.rs`, opens AAudio with
   `AAudioStreamBuilder_setSampleRate(builder, format.sample_rate())` — the guest
   ring's own rate — so no format mismatch arises and no conversion is needed.
   `audio_bridge::open_platform` has no fallback to a device-native rate, and
   `audio_queue.rs` documents "No resampling … in this subset". Wiring it would
   mean adding a rate-fallback path into the host sink (not my file, and no such
   code exists today), so I did not fake a caller. The module stays registered
   nowhere and its 10 tests stand as the ready implementation.
2. `audio_audioqueue_buffer_refill` is wired only on the render side. Refill
   latency needs the moment a refilled buffer comes back from the guest
   callback; the only site with both the buffer and its frame count is
   `AudioQueueEnqueueBuffer` in `audio_queue_api.rs`, and the frame count there
   depends on the queue's sample encoding (`audio_queue`'s `output.bytes()`),
   which has no accessor. Guessing f32 stride would report invented frame
   counts, so `refills`, `enqueues` and `refill_latency_ms` stay at zero while
   xruns/starvation/depth are real. Exact next step: expose
   `AudioQueues::frame_count(id, bytes)` and hook it there.
3. Guest-visible per-player volume has no setter path: there is no
   `AVAudioPlayer` implementation in the runtime (`matrix_defaults.rs` lists the
   class as unimplemented), so the gain stage runs at its documented 1.0 default.
   The stage is live on every buffer; nothing fake is reported.
4. Ring/Silent switch state has no host source on Android, which is the module's
   designed `Unknown` outcome: output is never silenced on that basis alone and
   `session_gate_line` logs the gap once per category change.

## Requested integration

Apply exactly; anchors are from the current working tree. Nothing here touches
an agent-owned audio module.

### 1. `crates/wineglass-frameworks/src/lib.rs`

Module registration — replace

```rust
mod audio_bridge;
mod audio_file_api;
```

with

```rust
mod audio_audio_latency_reporting;
mod audio_audio_recording_refusal_path;
mod audio_audio_volume_control;
mod audio_audiounit_render_callback;
mod audio_audioqueue_buffer_refill;
mod audio_bridge;
mod audio_file_api;
```

and replace

```rust
mod audio_file_mp3;
mod audio_queue;
```

with

```rust
mod audio_file_mp3;
mod audio_mute_switch_behaviour;
mod audio_openal_buffer_queue;
mod audio_queue;
```

State — after `    audio_session: audio_session::AudioSession,` add

```rust
    /// Guest audio output bridge, for session properties that reach the output
    /// stage (volume, mute, category, latency).
    pub audio_bridge: Option<AudioBridge>,
    /// OpenAL buffer/source queue state for the `al*` entry points.
    pub al: audio_openal_buffer_queue::AlState,
```

(`FrameworkState` derives `Default` and `Clone`; both field types satisfy both.)

Install — in `install_guest_audio`, after the
`state.lock().unwrap().audio_session.set_available(bridge.enabled());` statement
add

```rust
    audio_openal_buffer_queue::guest::install(registry, Arc::clone(state));
    state.lock().unwrap().audio_bridge = Some(bridge.clone());
```

Class dispatch — after the `audio_session::class_message` block (line ~1921) add

```rust
                    if let Some(result) = audio_audio_recording_refusal_path::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
```

Instance dispatch — before the `audio_session::instance_message` block (line
~2861) add

```rust
                if let Some(result) = audio_audio_recording_refusal_path::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
```

### 2. `crates/wineglass-frameworks/src/audio_session.rs`

After `fn output_only(self) -> bool { … }` inside `impl Category` add

```rust
    /// The `AVAudioSessionCategory*` symbol this enum came from, so the output
    /// stage applies the same switch rule the session reports.
    fn symbol(self) -> &'static str {
        match self {
            Self::Ambient => "AVAudioSessionCategoryAmbient",
            Self::SoloAmbient => "AVAudioSessionCategorySoloAmbient",
            Self::Playback => "AVAudioSessionCategoryPlayback",
            Self::Record => "AVAudioSessionCategoryRecord",
            Self::PlayAndRecord => "AVAudioSessionCategoryPlayAndRecord",
            Self::MultiRoute => "AVAudioSessionCategoryMultiRoute",
            Self::AudioProcessing => "AVAudioSessionCategoryAudioProcessing",
        }
    }
```

After `set_virtual_output` inside `impl AudioSession` add

```rust
    /// The guest-facing route this session reports, `(rate, channels, frames)`.
    pub(super) fn route(&self) -> (u32, u16, u32) {
        (self.virtual_rate, self.virtual_channels, self.virtual_frames)
    }
```

In `instance_message`, in the first `match name { … }` block, before `_ => {}`
add

```rust
        "outputVolume" => {
            return Some(crate::audio_audio_volume_control::session_output_volume(g))
        }
        "inputLatency" => {
            return Some(crate::audio_audio_latency_reporting::session_input_latency(g))
        }
        "outputLatency" => {
            return Some(crate::audio_audio_latency_reporting::session_output_latency(g))
        }
        "isOutputMuted" => {
            return Some(crate::audio_mute_switch_behaviour::session_is_output_muted(g))
        }
```

Before `let error = match name {` add

```rust
    match name {
        "setOutputVolume:" => {
            return Some(crate::audio_audio_volume_control::session_set_output_volume(g))
        }
        "setOutputMuted:" => {
            let muted = a.args[2] as u8 != 0;
            let result = crate::audio_mute_switch_behaviour::session_set_output_muted(g, muted);
            if let Some(line) = crate::audio_mute_switch_behaviour::session_gate_line(g) {
                eprintln!("{line}");
            }
            return Some(result);
        }
        _ => {}
    }
```

In the `"setCategory:error:"` arm, after `g.audio_session.category = category;` add

```rust
            crate::audio_mute_switch_behaviour::session_set_category(g, category.symbol());
            if let Some(line) = crate::audio_mute_switch_behaviour::session_gate_line(g) {
                eprintln!("{line}");
            }
```

### 3. `crates/wineglass-frameworks/src/audio_bridge.rs`

Imports — after `use super::audio_unit::{RemoteIo, CHANNEL_LAYOUT};` add

```rust
use super::audio_audio_volume_control::OutputStage;
use super::audio_audiounit_render_callback::{Pass, RenderTelemetry, Rendered};
use super::audio_mute_switch_behaviour::MuteState;
```

`Sink` trait — add a defaulted method so an unmeasured sink is explicit:

```rust
    /// Host-measured output latency in milliseconds, when the sink measures it.
    fn output_latency_ms(&self) -> Option<f64> {
        None
    }
```

In `impl Sink for wineglass_host::audio_aaudio::AaudioOutput` add

```rust
    fn output_latency_ms(&self) -> Option<f64> {
        self.latency_ms()
    }
```

`struct State` — add fields

```rust
    gain: OutputStage,
    mute: MuteState,
    telemetry: Option<RenderTelemetry>,
    render_pass: Option<Pass>,
```

In `with_provider`'s `State { … }` literal add

```rust
                gain: OutputStage::new(),
                mute: MuteState::default(),
                telemetry: None,
                render_pass: None,
```

Inside `impl AudioBridge`, after `pub fn metrics(&self)`, add

```rust
    /// `-[AVAudioSession outputVolume]`: the user's device volume, never a value
    /// guest code wrote.
    pub fn output_volume(&self) -> f32 {
        self.0.lock().unwrap().gain.output_volume()
    }

    /// A guest write to the read-only system volume: refused and ranked-logged.
    pub fn refuse_guest_volume(&self) -> Result<(), super::audio_audio_volume_control::VolumeFailure> {
        self.0.lock().unwrap().gain.refuse_guest_volume()
    }

    /// `-[AVAudioSession isOutputMuted]`.
    pub fn output_muted(&self) -> bool {
        self.0.lock().unwrap().mute.output_muted()
    }

    /// `-[AVAudioSession setOutputMuted:]`, applied from the next buffer.
    pub fn set_output_muted(&self, muted: bool) {
        self.0.lock().unwrap().mute.set_output_muted(muted);
    }

    /// Follow the session category, so the silent-switch rule applies to the
    /// next buffer. False for a symbol Apple's table does not define.
    pub fn set_output_category(&self, category: &str) -> bool {
        self.0.lock().unwrap().mute.set_category(category)
    }

    /// One line when the switch state has no host source, else nothing.
    pub fn output_switch_gate(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .mute
            .gate_reason()
            .map(|reason| format!("[AudioToolbox] output gate: {reason}"))
    }

    /// Host-measured output latency of the open sink, if it measures one.
    pub fn output_latency_ms(&self) -> Option<f64> {
        let s = self.0.lock().unwrap();
        s.output
            .as_ref()
            .and_then(|out| out.sink.output_latency_ms())
    }

    /// The render-callback measurements for the last run, one log line.
    pub fn render_telemetry(&self) -> Option<String> {
        self.0.lock().unwrap().telemetry.as_ref().map(|t| t.report())
    }
```

`prepare_next` — after `s.in_flight = Some(id);` add

```rust
        let pass = s
            .telemetry
            .as_mut()
            .map(|telemetry| telemetry.begin(now_seconds()));
        s.render_pass = pass;
```

`finish` — replace

```rust
        let samples = s.unit.finish_render(id, status, mem)?;
        let out = s
```

with

```rust
        let mut samples = s.unit.finish_render(id, status, mem)?;
        let channels = s
            .output
            .as_ref()
            .filter(|o| o.id == id)
            .map_or(0, |o| usize::from(o.producer.format().channels()));
        s.gain.apply(&mut samples, channels as u16);
        if s.mute.plan().silenced {
            super::audio_mute_switch_behaviour::apply_silence(&mut samples);
        }
        let rendered_frames = if channels == 0 {
            0
        } else {
            (samples.len() / channels) as u32
        };
        if let (Some(telemetry), Some(pass)) = (s.telemetry.as_mut(), s.render_pass.take()) {
            telemetry.finish(
                pass,
                now_seconds(),
                Rendered {
                    status,
                    frames: rendered_frames,
                    silence_frames: 0,
                },
            );
        }
        let out = s
```

(The existing `let channels = usize::from(out.producer.format().channels());`
below stays; it shadows the value computed above for the PCM accounting.)

`State::start` — after `self.output = output;` add

```rust
        let telemetry = self.output.as_ref().map(|out| {
            RenderTelemetry::new(
                out.producer.format().sample_rate(),
                out.render_frames,
                now_seconds(),
            )
        });
        self.telemetry = telemetry;
        self.render_pass = None;
```

`State::stop` — after `self.unit.stop(id)?;` add

```rust
        if let Some(telemetry) = self.telemetry.take() {
            eprintln!("{}", telemetry.report());
        }
```

Near `fn count_nonzero_frames` add the session clock:

```rust
/// Session time in seconds from the host monotonic clock, the epoch the render
/// telemetry uses.
fn now_seconds() -> f64 {
    wineglass_host::time::monotonic_nanos() as f64 / 1e9
}
```

### 4. `crates/wineglass-frameworks/src/audio_queue_api.rs`

Import — after `use super::audio_queue::{AudioQueues, Refill, Render};` add

```rust
use super::audio_audioqueue_buffer_refill::Monitor;
```

`struct Bridge` — add the field

```rust
    refill: Monitor,
```

(`Bridge` derives `Default`; `Monitor` implements `Default`.)

In `step`, replace

```rust
            Mode::Render {
                time,
                buffer,
                frames,
            } => {
                if let Render::Frames(_) = b.queues.render_into(mem, op.id, buffer, time, frames)? {
                    return Ok(None);
                }
            }
```

with

```rust
            Mode::Render {
                time,
                buffer,
                frames,
            } => {
                let outcome = b.queues.render_into(mem, op.id, buffer, time, frames)?;
                let now_us = wineglass_host::time::monotonic_nanos() / 1000;
                match &outcome {
                    Render::Frames(rendered) => b.refill.note_render(op.id, *rendered, now_us),
                    Render::NeedInput => b.refill.note_render(op.id, 0, now_us),
                }
                if let Render::Frames(_) = outcome {
                    return Ok(None);
                }
            }
```

## Exact next step

Apply the patch, then run

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_audio \
  /tmp/wg-build.sh test -p wineglass-frameworks --offline --locked audio -- --nocapture
```

once the unrelated `uikit_uisegmentedcontrol.rs` compile errors are fixed; that
run is the first in-tree execution of these modules. Then expose
`AudioQueues::frame_count(id, bytes)` and hook the enqueue site to close the
refill-latency gap.
