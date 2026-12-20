//! Register the supported guest AudioToolbox operations and feed a real host
//! output. The Machine invokes each returned render callback outside our lock.
use super::audio_audio_volume_control::OutputStage;
use super::audio_audiounit_render_callback::{Pass, RenderTelemetry, Rendered};
use super::audio_mute_switch_behaviour::MuteState;
pub use super::audio_unit::GuestRenderCall;
use super::audio_unit::{RemoteIo, CHANNEL_LAYOUT};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wineglass_host::audio_output::{pcm_ring, PcmConsumer, PcmDiagnostics, PcmProducer};
use wineglass_runtime::memory::GuestMemory;
use wineglass_runtime::stubs::{stub_handler, StubOutcome, StubRegistry};

const PARAM: i32 = -50;
const INVALID_ELEMENT: i32 = -10877;
const NO_CONNECTION: i32 = -10876;
const BUSY: i32 = -10863;
const DEVICE_FRAMES: usize = 256;
/// Guest PCM the host ring keeps ahead of the device. Windows drains it from a
/// worker thread, so four device blocks are enough there. Android's AAudio
/// callback pulls on the same phone CPU the guest loop runs on, and the guest
/// is only asked for more samples once per display tick, so the same shallow
/// ring runs dry between pumps and playback stutters. A deeper cushion on
/// Android keeps the device fed across a late pump.
#[cfg(target_os = "android")]
const RING_FRAMES: usize = DEVICE_FRAMES * 32;
#[cfg(not(target_os = "android"))]
const RING_FRAMES: usize = DEVICE_FRAMES * 4;
const TRACE_BUDGET: u32 = 64;

/// Only structural AudioToolbox metadata; never pointers, user data or PCM.
struct OutputTrace(AtomicU32);
impl OutputTrace {
    fn new(enabled: bool) -> Self {
        Self(AtomicU32::new(if enabled { TRACE_BUDGET } else { 0 }))
    }
    fn take_slot(&self) -> bool {
        let mut remaining = self.0.load(Ordering::Relaxed);
        while remaining != 0 {
            match self.0.compare_exchange_weak(
                remaining,
                remaining - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(observed) => remaining = observed,
            }
        }
        false
    }
    fn record(&self, message: impl FnOnce() -> String) {
        if self.take_slot() {
            eprintln!("[AudioToolbox:trace] {}", message());
        }
    }
}

fn fourcc(v: u32) -> String {
    match &v.to_be_bytes() {
        b"auou" => "auou".into(),
        b"rioc" => "rioc".into(),
        b"appl" => "appl".into(),
        b"lpcm" => "lpcm".into(),
        _ => format!("0x{v:08x}"),
    }
}

fn word(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn property_description(property: u32, bytes: &[u8]) -> String {
    if property == CHANNEL_LAYOUT && bytes.len() >= 12 {
        return format!(
            " layout=0x{:08x} bitmap=0x{:x} descriptions={}",
            word(bytes, 0),
            word(bytes, 4),
            word(bytes, 8)
        );
    }
    if property != 8 || bytes.len() != 40 {
        return String::new();
    }
    let rate = f64::from_le_bytes(bytes[..8].try_into().unwrap());
    format!(
        " format={} rate={rate:.3} channels={} flags=0x{:x} bits={} bytes/frame={}",
        fourcc(word(bytes, 8)),
        word(bytes, 28),
        word(bytes, 12),
        word(bytes, 32),
        word(bytes, 24)
    )
}

trait Sink: Send {
    fn running(&self) -> bool;
    fn stop(self: Box<Self>) -> bool;
    fn advance_probe_tick(&mut self) {}

    /// Host-measured output latency in milliseconds, when the sink measures it.
    fn output_latency_ms(&self) -> Option<f64> {
        None
    }
}

/// Headless diagnostics consume PCM only in memory. There is no host device,
/// thread, sample capture, or wall-time dependency.
struct ProbeSink {
    consumer: PcmConsumer,
    frame_remainder: u32,
}
impl Sink for ProbeSink {
    fn running(&self) -> bool {
        self.consumer.producer_open()
    }
    fn stop(self: Box<Self>) -> bool {
        true
    }
    fn advance_probe_tick(&mut self) {
        let format = self.consumer.format();
        let hz_units = format.sample_rate() + self.frame_remainder;
        self.frame_remainder = hz_units % 60;
        let mut frames = (hz_units / 60) as usize;
        frames = frames.min(self.consumer.available_frames());
        let channels = usize::from(format.channels());
        let mut discard = [0f32; DEVICE_FRAMES * 2];
        while frames > 0 {
            let slice = frames.min(DEVICE_FRAMES);
            match self.consumer.read_into(&mut discard[..slice * channels]) {
                Ok(report) if report.read_frames > 0 => frames -= report.read_frames,
                _ => break,
            }
        }
    }
}

#[cfg(windows)]
impl Sink for wineglass_host::audio_windows::WindowsPcmOutput {
    fn running(&self) -> bool {
        self.is_running()
    }

    fn stop(self: Box<Self>) -> bool {
        match (*self).stop() {
            Ok(()) => true,
            Err(e) => {
                eprintln!("[AudioToolbox] output stop failed: {e}");
                false
            }
        }
    }
}

#[cfg(windows)]
impl Sink for wineglass_host::audio_wasapi::WasapiOutput {
    fn running(&self) -> bool {
        self.is_running()
    }

    fn stop(self: Box<Self>) -> bool {
        match (*self).stop() {
            Ok(()) => true,
            Err(error) => {
                eprintln!("[AudioToolbox] WASAPI output stop failed: {error}");
                false
            }
        }
    }
}

#[cfg(target_os = "android")]
impl Sink for wineglass_host::audio_aaudio::AaudioOutput {
    fn running(&self) -> bool {
        self.is_running()
    }

    fn output_latency_ms(&self) -> Option<f64> {
        self.latency_ms()
    }

    fn stop(self: Box<Self>) -> bool {
        match (*self).stop() {
            Ok(()) => true,
            Err(error) => {
                eprintln!("[AudioToolbox] AAudio output stop failed: {error}");
                false
            }
        }
    }
}

fn open_platform(consumer: PcmConsumer, frames: usize) -> Result<Box<dyn Sink>, i32> {
    #[cfg(windows)]
    {
        if std::env::var("WINEGLASS_AUDIO_BACKEND").as_deref() == Ok("wasapi") {
            return wineglass_host::audio_wasapi::WasapiOutput::start(consumer)
                .map(|output| Box::new(output) as Box<dyn Sink>)
                .map_err(|error| {
                    eprintln!("[AudioToolbox] requested WASAPI output open failed: {error}");
                    NO_CONNECTION
                });
        }

        wineglass_host::audio_windows::WindowsPcmOutput::start(consumer, frames)
            .map(|v| Box::new(v) as Box<dyn Sink>)
            .map_err(|e| {
                eprintln!("[AudioToolbox] output open failed: {e}");
                NO_CONNECTION
            })
    }
    #[cfg(target_os = "android")]
    {
        // Four device blocks of cushion: enough that a late guest pump does not
        // open a hole in the output, still small enough to stay in step with
        // what the game is drawing.
        wineglass_host::audio_aaudio::AaudioOutput::start(consumer, frames * 4)
            .map(|v| Box::new(v) as Box<dyn Sink>)
            .map_err(|e| {
                eprintln!("[AudioToolbox] AAudio output open failed: {e}");
                NO_CONNECTION
            })
    }
    #[cfg(not(any(windows, target_os = "android")))]
    {
        let _ = (consumer, frames);
        Err(NO_CONNECTION)
    }
}

type OpenSink = dyn Fn(PcmConsumer, usize) -> Result<Box<dyn Sink>, i32> + Send + Sync;

struct Running {
    id: u64,
    sink: Box<dyn Sink>,
    producer: PcmProducer,
    render_frames: u32,
    diagnostics: PcmDiagnostics,
    trace_window: Option<TransportWindow>,
}

/// Per-bridge PCM evidence, not proof of audible playback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioMetrics {
    /// True only while the host sink and its consumer are still connected.
    pub endpoint_running: bool,
    /// Successfully enqueued guest PCM frames, including silence.
    pub enqueued_frames: u64,
    /// Enqueued frames with at least one nonzero channel.
    pub nonzero_frames: u64,
    /// Nonzero frames in the most recent enqueued callback batch of this run.
    pub last_batch_nonzero_frames: u32,
    /// Consumer-generated underrun silence; distinct from guest-delivered zero PCM.
    pub transport_underrun_frames: u64,
}

impl AudioMetrics {
    pub fn guest_zero_frames(&self) -> u64 {
        self.enqueued_frames.saturating_sub(self.nonzero_frames)
    }
}

struct TransportWindow {
    since: Instant,
    // Cumulative (guest frames, guest zero frames, transport underrun frames).
    previous: [u64; 3],
}

impl TransportWindow {
    fn interval(&mut self, now: Instant, current: [u64; 3]) -> Option<(u128, [u64; 3])> {
        let elapsed = now.saturating_duration_since(self.since);
        if elapsed < Duration::from_secs(1) {
            return None;
        }
        let previous = std::mem::replace(&mut self.previous, current);
        self.since = now;
        Some((
            elapsed.as_millis(),
            std::array::from_fn(|i| current[i].saturating_sub(previous[i])),
        ))
    }
}

struct State {
    enabled: bool,
    probe_mode: bool,
    transport_trace: bool,
    open: Arc<OpenSink>,
    unit: RemoteIo,
    output: Option<Running>,
    in_flight: Option<u64>,
    metrics: AudioMetrics,
    gain: OutputStage,
    mute: MuteState,
    telemetry: Option<RenderTelemetry>,
    render_pass: Option<Pass>,
}

#[derive(Clone)]
pub struct AudioBridge(Arc<Mutex<State>>, Arc<OutputTrace>);

impl std::fmt::Debug for AudioBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AudioBridge").finish_non_exhaustive()
    }
}

impl AudioBridge {
    /// This is a per-Machine opt-in, not an instruction to open a device.
    /// No support is advertised when the host platform cannot provide it.
    pub fn new(enabled: bool) -> Self {
        Self::with_provider(
            enabled && (cfg!(windows) || cfg!(target_os = "android")),
            open_platform,
        )
    }

    /// Device-free diagnostic provider for the explicitly enabled headless CLI.
    /// Success exercises the guest API and guest PCM path only, not host playback.
    pub fn headless_probe() -> Self {
        let bridge = Self::with_provider(true, |consumer, _| {
            Ok(Box::new(ProbeSink {
                consumer,
                frame_remainder: 0,
            }))
        });
        bridge.0.lock().unwrap().probe_mode = true;
        bridge
    }

    /// Advance the probe by one 60 Hz headless display tick.
    pub fn advance_probe_tick(&self) {
        let mut s = self.0.lock().unwrap();
        if s.probe_mode {
            if let Some(output) = &mut s.output {
                output.sink.advance_probe_tick();
            }
        }
    }

    fn with_provider(
        enabled: bool,
        open: impl Fn(PcmConsumer, usize) -> Result<Box<dyn Sink>, i32> + Send + Sync + 'static,
    ) -> Self {
        let trace = std::env::var("WINEGLASS_AUDIO_TRACE").as_deref() == Ok("1");
        Self(
            Arc::new(Mutex::new(State {
                enabled,
                probe_mode: false,
                transport_trace: enabled && trace,
                open: Arc::new(open),
                unit: RemoteIo::default(),
                output: None,
                in_flight: None,
                metrics: AudioMetrics::default(),
                gain: OutputStage::new(),
                mute: MuteState::default(),
                telemetry: None,
                render_pass: None,
            })),
            Arc::new(OutputTrace::new(enabled && trace)),
        )
    }

    /// True if this Machine explicitly opted into a known output provider.
    /// This is not a claim that a device has opened or produced audible data.
    pub fn enabled(&self) -> bool {
        self.0.lock().unwrap().enabled
    }

    /// Inspect validated PCM counters without pulling audio or running guest code.
    pub fn metrics(&self) -> AudioMetrics {
        let s = self.0.lock().unwrap();
        let mut metrics = s.metrics;
        if let Some(output) = &s.output {
            metrics.transport_underrun_frames = metrics
                .transport_underrun_frames
                .saturating_add(output.diagnostics.underrun_frames());
        }
        let running = s
            .output
            .as_ref()
            .is_some_and(|out| out.sink.running() && out.producer.consumer_open());
        metrics.endpoint_running = running && !s.probe_mode;
        if !running {
            metrics.last_batch_nonzero_frames = 0;
        }
        metrics
    }

    /// `-[AVAudioSession outputVolume]`: the user's device volume, never a value
    /// guest code wrote.
    pub fn output_volume(&self) -> f32 {
        self.0.lock().unwrap().gain.output_volume()
    }

    /// A guest write to the read-only system volume: refused and ranked-logged.
    pub fn refuse_guest_volume(
        &self,
    ) -> Result<(), super::audio_audio_volume_control::VolumeFailure> {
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
        self.0
            .lock()
            .unwrap()
            .telemetry
            .as_ref()
            .map(|t| t.report())
    }

    /// Prepare at most one callback, in small blocks limited by both the
    /// configured slice size and frames drained by the real device. Callers
    /// can request a few callbacks per Machine tick to refill the bounded ring.
    /// The caller must complete or abort each call before requesting another.
    pub fn prepare_next(&self, mem: &mut GuestMemory) -> Result<Option<GuestRenderCall>, i32> {
        let mut s = self.0.lock().unwrap();
        if s.in_flight.is_some() {
            return Ok(None);
        }
        let Some(out) = &s.output else {
            return Ok(None);
        };
        if !out.sink.running() || !out.producer.consumer_open() {
            let id = out.id;
            let _ = s.stop(id);
            return Err(NO_CONNECTION);
        }
        let (id, frames) = (out.id, out.render_frames);
        if out.producer.free_frames() < frames as usize {
            return Ok(None);
        }
        let call = s.unit.prepare_render(id, frames, mem)?;
        s.in_flight = Some(id);
        let pass = s
            .telemetry
            .as_mut()
            .map(|telemetry| telemetry.begin(now_seconds()));
        s.render_pass = pass;
        Ok(Some(call))
    }

    /// Copy and validate the returned PCM. Propagate a failed guest callback,
    /// disconnected stream or partial write rather than claiming success.
    pub fn finish(&self, status: i32, mem: &mut GuestMemory) -> Result<(), i32> {
        let mut s = self.0.lock().unwrap();
        let id = s.in_flight.take().ok_or(PARAM)?;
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
        let render_pass = s.render_pass.take();
        if let (Some(telemetry), Some(pass)) = (s.telemetry.as_mut(), render_pass) {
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
            .output
            .as_mut()
            .filter(|o| o.id == id)
            .ok_or(NO_CONNECTION)?;
        let channels = usize::from(out.producer.format().channels());
        let wrote = out.producer.try_push(&samples).map_err(|_| NO_CONNECTION)?;
        let nonzero = count_nonzero_frames(&samples[..wrote.written_frames * channels], channels);
        let first = nonzero != 0 && s.metrics.nonzero_frames == 0;
        s.metrics.enqueued_frames = s
            .metrics
            .enqueued_frames
            .saturating_add(wrote.written_frames as u64);
        s.metrics.nonzero_frames = s.metrics.nonzero_frames.saturating_add(nonzero as u64);
        s.metrics.last_batch_nonzero_frames = nonzero as u32;
        let probe_mode = s.probe_mode;
        let current = [s.metrics.enqueued_frames, s.metrics.guest_zero_frames()];
        let transport = s.output.as_mut().and_then(|output| {
            let window = output.trace_window.as_mut()?;
            let (elapsed, counts) = window.interval(
                Instant::now(),
                [current[0], current[1], output.diagnostics.underrun_frames()],
            )?;
            let capacity = output.producer.capacity_frames();
            Some((
                elapsed,
                counts,
                capacity - output.producer.free_frames(),
                capacity,
            ))
        });
        drop(s);
        if let Some((elapsed, [guest, zeros, underrun], queued, capacity)) = transport {
            self.1.record(|| format!(
                "PCM transport elapsed_ms={elapsed} guest_frames={guest} guest_zero_frames={zeros} underrun_frames={underrun} ring_frames={queued}/{capacity}"
            ));
        }
        if first {
            if probe_mode {
                eprintln!(
                    "[AudioToolbox:PROBE] first nonzero PCM reached the test queue; no device"
                );
            } else {
                eprintln!("[AudioToolbox] first nonzero PCM reached the output queue");
            }
        }
        if wrote.dropped_frames != 0 {
            return Err(BUSY);
        }
        Ok(())
    }

    /// Free guest scratch if Machine execution traps or hits a work budget.
    pub fn abort(&self, mem: &mut GuestMemory) -> Result<(), i32> {
        let mut s = self.0.lock().unwrap();
        let id = s.in_flight.take().ok_or(PARAM)?;
        s.unit.abort_render(id, mem)
    }
}

impl State {
    fn start(&mut self, id: u64) -> Result<(), i32> {
        if !self.enabled {
            return Err(NO_CONNECTION);
        }
        if let Some(out) = &self.output {
            if out.id != id {
                return Err(PARAM);
            }
            if out.sink.running() && out.producer.consumer_open() {
                return Ok(());
            }
            self.stop(id)?;
        }
        // RemoteIO validates the property; the host worker can consume larger
        // fixed blocks while the guest receives its configured smaller slices.
        let data = self.unit.get_property(id, 14, 0, 0)?;
        let maximum = u32::from_le_bytes(data.try_into().map_err(|_| PARAM)?);
        let render_frames = maximum.min(DEVICE_FRAMES as u32);
        let mut output = None;
        let trace = self.transport_trace && !self.probe_mode;
        let counters = [
            self.metrics.enqueued_frames,
            self.metrics.guest_zero_frames(),
        ];
        self.unit.start(id, |format| {
            let Ok((producer, consumer)) = pcm_ring(format, RING_FRAMES) else {
                return false;
            };
            let Ok(sink) = (self.open)(consumer, DEVICE_FRAMES) else {
                return false;
            };
            if !sink.running() || !producer.consumer_open() {
                return false;
            }
            let diagnostics = producer.diagnostics();
            let trace_window = trace.then(|| TransportWindow {
                since: Instant::now(),
                previous: [counters[0], counters[1], diagnostics.underrun_frames()],
            });
            output = Some(Running {
                id,
                sink,
                producer,
                render_frames,
                diagnostics,
                trace_window,
            });
            true
        })?;
        self.output = output;
        let telemetry = self.output.as_ref().map(|out| {
            RenderTelemetry::new(
                out.producer.format().sample_rate(),
                out.render_frames,
                now_seconds(),
            )
        });
        self.telemetry = telemetry;
        self.render_pass = None;
        self.metrics.last_batch_nonzero_frames = 0;
        Ok(())
    }

    fn stop(&mut self, id: u64) -> Result<(), i32> {
        if self.in_flight == Some(id) {
            // Guest code can call back into AudioToolbox while rendering.
            // Don't invalidate scratch or wait on our own active callback.
            return Err(BUSY);
        }
        let Some(out) = &self.output else {
            return self.unit.stop(id);
        };
        if out.id != id {
            return Err(PARAM);
        }
        let Running {
            sink,
            producer,
            diagnostics,
            ..
        } = self.output.take().unwrap();
        drop(producer);
        let stopped = sink.stop();
        self.metrics.transport_underrun_frames = self
            .metrics
            .transport_underrun_frames
            .saturating_add(diagnostics.underrun_frames());
        self.unit.stop(id)?;
        if let Some(telemetry) = self.telemetry.take() {
            eprintln!("{}", telemetry.report());
        }
        if stopped {
            Ok(())
        } else {
            Err(NO_CONNECTION)
        }
    }
}

/// Frames with at least one nonzero sample, in one pass without iterator
/// adapters (this runs once per pump on the guest thread).
/// Session time in seconds from the host monotonic clock, the epoch the render
/// telemetry uses.
fn now_seconds() -> f64 {
    wineglass_host::time::monotonic_nanos() as f64 / 1e9
}

fn count_nonzero_frames(samples: &[f32], channels: usize) -> usize {
    let mut n = 0;
    for frame in samples.chunks_exact(channels) {
        let mut any = false;
        for &v in frame {
            any |= v != 0.0;
        }
        n += usize::from(any);
    }
    n
}

fn osstatus(status: Result<(), i32>) -> StubOutcome {
    StubOutcome::Return(status.err().unwrap_or(0) as u32 as u64)
}

fn property_args(args: &[u64; 8]) -> (u64, u32, u32, u32) {
    // ARM64 UInt32 arguments use the low half of each argument register.
    (args[0], args[1] as u32, args[2] as u32, args[3] as u32)
}

fn range(mem: &GuestMemory, addr: u64, n: u64) -> bool {
    addr != 0 && mem.is_mapped(addr, n)
}

fn overlaps(a: u64, alen: u64, b: u64, blen: u64) -> bool {
    a < b.saturating_add(blen) && b < a.saturating_add(alen)
}

pub(super) fn install(reg: &mut StubRegistry, shared: AudioBridge) {
    shared
        .1
        .record(|| "installed output-only provider; endpoint not opened".into());
    let b = shared.clone();
    reg.register(
        "AudioComponentFindNext",
        stub_handler(move |a, m, _| {
            if a.args[1] == 0 {
                b.1.record(|| "AudioComponentFindNext no descriptor".into());
                return StubOutcome::Return(0);
            }
            let Ok(d) = m.read_bytes(a.args[1], 20) else {
                b.1.record(|| "AudioComponentFindNext unreadable descriptor".into());
                return StubOutcome::Return(0);
            };
            let component = {
                let s = b.0.lock().unwrap();
                s.unit.find_next(a.args[0], &d, s.enabled)
            };
            b.1.record(|| format!(
                "AudioComponentFindNext type={} subtype={} manufacturer={} flags=0x{:x} mask=0x{:x} matched={}",
                fourcc(word(&d,0)), fourcc(word(&d,4)), fourcc(word(&d,8)),
                word(&d,12), word(&d,16), component != 0));
            StubOutcome::Return(component)
        }),
    );
    let b = shared.clone();
    reg.register(
        "AudioComponentInstanceNew",
        stub_handler(move |a, m, _| {
            let status = (|| {
                let mut s = b.0.lock().unwrap();
                if !s.enabled {
                    return Err(NO_CONNECTION);
                }
                let dst = a.args[1];
                if !range(m, dst, 8) {
                    return Err(PARAM);
                }
                let id = s.unit.new_instance(a.args[0])?;
                m.write_u64(dst, id).map_err(|_| PARAM)
            })();
            b.1.record(|| {
                format!(
                    "AudioComponentInstanceNew status={}",
                    status.err().unwrap_or(0)
                )
            });
            osstatus(status)
        }),
    );
    let b = shared.clone();
    reg.register(
        "AudioUnitSetProperty",
        stub_handler(move |a, m, _| {
            let (id, p, scope, element) = property_args(&a.args);
            let n = a.args[5] as u32;
            // Bound every guest allocation before reading. The single variable-
            // length layout property supports at most two channel descriptions.
            let valid_size = if p == CHANNEL_LAYOUT { matches!(n, 12 | 32 | 52) } else { matches!(n, 4 | 16 | 40) };
            let input = if valid_size && range(m, a.args[4], u64::from(n)) {
                m.read_bytes(a.args[4], n as usize).map_err(|_| PARAM)
            } else {
                Err(PARAM)
            };
            let status = input.as_ref().map_err(|&e| e).and_then(|bytes| {
               b.0.lock().unwrap().unit.set_property(id, p, scope, element, bytes)
            });
            b.1.record(|| format!("AudioUnitSetProperty property={p} scope={scope} element={element} size={n} status={}{}",
                 status.err().unwrap_or(0), property_description(p, input.as_deref().unwrap_or(&[]))));
            osstatus(status)
        }),
    );
    let b = shared.clone();
    reg.register(
        "AudioUnitGetProperty",
        stub_handler(move |a, m, _| {
            let (id, p, scope, element) = property_args(&a.args);
            let status = (|| {
                let data =
                    b.0.lock()
                        .unwrap()
                        .unit
                        .get_property(id, p, scope, element)?;
                let (dst, size) = (a.args[4], a.args[5]);
                if !range(m, size, 4)
                    || !range(m, dst, data.len() as u64)
                    || overlaps(dst, data.len() as u64, size, 4)
                {
                    return Err(PARAM);
                }
                let capacity = m.read_u32(size).map_err(|_| PARAM)?;
                if (capacity as usize) < data.len() {
                    return Err(PARAM);
                }
                m.write_bytes(dst, &data).map_err(|_| PARAM)?;
                m.write_u32(size, data.len() as u32).map_err(|_| PARAM)
            })();
            b.1.record(|| {
                format!(
                    "AudioUnitGetProperty property={p} scope={scope} element={element} status={}",
                    status.err().unwrap_or(0)
                )
            });
            osstatus(status)
        }),
    );
    for (name, f) in [
        (
            "AudioUnitInitialize",
            op_initialize as fn(&mut State, u64) -> Result<(), i32>,
        ),
        ("AudioUnitUninitialize", op_uninitialize),
        ("AudioComponentInstanceDispose", op_dispose),
        ("AudioOutputUnitStart", State::start),
        ("AudioOutputUnitStop", State::stop),
    ] {
        let b = shared.clone();
        reg.register(
            name,
            stub_handler(move |a, _, _| {
                let status = f(&mut b.0.lock().unwrap(), a.args[0]);
                b.1.record(|| format!("{name} status={}", status.err().unwrap_or(0)));
                osstatus(status)
            }),
        );
    }
    // RemoteIO delivers speaker PCM by pulling the registered input callback.
    // It does not expose a simulated microphone or an offline output mixer.
    reg.register(
        "AudioUnitRender",
        stub_handler(move |a, _, _| {
            let bus = a.args[3] as u32;
            let status = match bus {
                0 => BUSY,
                1 => NO_CONNECTION,
                _ => INVALID_ELEMENT,
            };
            shared.1.record(|| {
                format!(
                    "AudioUnitRender bus={bus} frames={} status={status}",
                    a.args[4] as u32
                )
            });
            osstatus(Err(status))
        }),
    );
}

fn op_initialize(s: &mut State, id: u64) -> Result<(), i32> {
    s.unit.initialize(id)
}
fn op_uninitialize(s: &mut State, id: u64) -> Result<(), i32> {
    s.unit.uninitialize(id)
}
fn op_dispose(s: &mut State, id: u64) -> Result<(), i32> {
    s.unit.dispose(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    const BASE: u64 = 0x10000;
    fn dispatch(r: &mut StubRegistry, m: &mut GuestMemory, name: &str, a: &[u64]) -> u64 {
        let mut args = [0; 8];
        args[..a.len()].copy_from_slice(a);
        match r.dispatch(name, args, 0, 0, 0, m) {
            Some(StubOutcome::Return(v)) => v,
            other => panic!("expected return from {name}: {other:?}"),
        }
    }
    fn mem() -> GuestMemory {
        let mut m = GuestMemory::new();
        m.map_region(BASE, 4096);
        m
    }
    fn configured(r: &mut StubRegistry, m: &mut GuestMemory) -> u64 {
        let c = dispatch(r, m, "AudioComponentFindNext", &[0, BASE]);
        assert_ne!(c, 0);
        assert_eq!(
            dispatch(r, m, "AudioComponentInstanceNew", &[c, BASE + 64]),
            0
        );
        let id = m.read_u64(BASE + 64).unwrap();
        m.write_u64(BASE + 80, BASE + 512).unwrap();
        m.write_u64(BASE + 88, 42).unwrap();
        assert_eq!(
            dispatch(r, m, "AudioUnitSetProperty", &[id, 23, 1, 0, BASE + 80, 16]),
            0
        );
        assert_eq!(dispatch(r, m, "AudioUnitInitialize", &[id]), 0);
        id
    }
    struct TestSink(Arc<AtomicUsize>);
    impl Sink for TestSink {
        fn running(&self) -> bool {
            true
        }
        fn stop(self: Box<Self>) -> bool {
            self.0.fetch_add(1, Ordering::SeqCst);
            true
        }
    }
    #[test]
    fn disabled_is_not_advertised_even_on_mapped_descriptor() {
        let b = AudioBridge::new(false);
        let mut r = StubRegistry::new();
        install(&mut r, b.clone());
        let mut m = mem();
        assert_eq!(
            dispatch(&mut r, &mut m, "AudioComponentFindNext", &[0, BASE]),
            0
        );
        assert_ne!(
            dispatch(&mut r, &mut m, "AudioComponentInstanceNew", &[1, BASE]),
            0
        );
        assert!(b.prepare_next(&mut m).unwrap().is_none());
    }
    #[test]
    fn invalid_guest_memory_does_not_consume_instance_or_write_result() {
        let b = AudioBridge::with_provider(true, |_, _| panic!("test does not open audio"));
        let mut r = StubRegistry::new();
        install(&mut r, b);
        let mut m = mem();
        assert_eq!(
            dispatch(&mut r, &mut m, "AudioComponentFindNext", &[0, 1]),
            0
        );
        let c = dispatch(&mut r, &mut m, "AudioComponentFindNext", &[0, BASE]);
        assert_ne!(c, 0);
        assert_ne!(
            dispatch(
                &mut r,
                &mut m,
                "AudioComponentInstanceNew",
                &[c, BASE + 4092]
            ),
            0
        );
        assert_eq!(
            dispatch(&mut r, &mut m, "AudioComponentInstanceNew", &[c, BASE + 64]),
            0
        );
        let id = m.read_u64(BASE + 64).unwrap();
        m.write_u32(BASE + 100, 39).unwrap();
        m.write_u32(BASE + 120, 0xdeadbeef).unwrap();
        assert_ne!(
            dispatch(
                &mut r,
                &mut m,
                "AudioUnitGetProperty",
                &[id, 8, 1, 0, BASE + 120, BASE + 100]
            ),
            0
        );
        assert_eq!(m.read_u32(BASE + 120).unwrap(), 0xdeadbeef);
        assert_eq!(m.read_u32(BASE + 100).unwrap(), 39);
        m.write_u32(BASE + 100, 100).unwrap();
        assert_eq!(
            dispatch(
                &mut r,
                &mut m,
                "AudioUnitGetProperty",
                &[id, 8, 1, 0, BASE + 120, BASE + 100]
            ),
            0
        );
        assert_eq!(m.read_u32(BASE + 100).unwrap(), 40);
        assert_eq!(m.read_u64(BASE + 120).unwrap(), 44100f64.to_bits());
        assert_ne!(
            dispatch(
                &mut r,
                &mut m,
                "AudioUnitSetProperty",
                &[id, 23, 1, 0, BASE, u32::MAX.into()]
            ),
            0
        );
    }
    #[test]
    fn failed_real_output_provider_never_arms_render() {
        let b = AudioBridge::with_provider(true, |_, _| Err(NO_CONNECTION));
        let mut r = StubRegistry::new();
        install(&mut r, b.clone());
        let mut m = mem();
        let id = configured(&mut r, &mut m);
        assert_ne!(dispatch(&mut r, &mut m, "AudioOutputUnitStart", &[id]), 0);
        assert!(b.prepare_next(&mut m).unwrap().is_none());
    }
    #[test]
    fn callback_samples_reach_ring_and_stop_is_blocked_during_callback() {
        let stop = Arc::new(AtomicUsize::new(0));
        let consumer = Arc::new(Mutex::new(None::<PcmConsumer>));
        let b = AudioBridge::with_provider(true, {
            let (stop, consumer) = (Arc::clone(&stop), Arc::clone(&consumer));
            move |rx, _| {
                *consumer.lock().unwrap() = Some(rx);
                Ok(Box::new(TestSink(Arc::clone(&stop))))
            }
        });
        let mut r = StubRegistry::new();
        install(&mut r, b.clone());
        let mut m = mem();
        let id = configured(&mut r, &mut m);
        assert_eq!(dispatch(&mut r, &mut m, "AudioOutputUnitStart", &[id]), 0);
        let c = b.prepare_next(&mut m).unwrap().unwrap();
        assert_eq!((c.function, c.args[0], c.args[3]), (BASE + 512, 42, 0));
        assert!(b.prepare_next(&mut m).unwrap().is_none());
        assert_ne!(dispatch(&mut r, &mut m, "AudioOutputUnitStop", &[id]), 0);
        let ptr = m.read_u64(c.args[5] + 16).unwrap();
        m.write_u32(ptr, 0.5f32.to_bits()).unwrap();
        b.finish(0, &mut m).unwrap();
        assert!(!m.is_mapped(ptr, 4));
        let mut rx = consumer.lock().unwrap();
        let mut out = vec![f32::NAN; c.args[4] as usize * 2];
        assert_eq!(
            rx.as_mut()
                .unwrap()
                .read_into(&mut out)
                .unwrap()
                .read_frames,
            c.args[4] as usize
        );
        assert_eq!(&out[..3], &[0.5, 0., 0.]);
        drop(rx);
        let c = b.prepare_next(&mut m).unwrap().unwrap();
        b.abort(&mut m).unwrap();
        assert!(!m.is_mapped(c.args[5], 24));
        assert_eq!(dispatch(&mut r, &mut m, "AudioOutputUnitStop", &[id]), 0);
        assert_eq!(stop.load(Ordering::SeqCst), 1);
        assert_eq!(dispatch(&mut r, &mut m, "AudioUnitUninitialize", &[id]), 0);
        assert_eq!(
            dispatch(&mut r, &mut m, "AudioComponentInstanceDispose", &[id]),
            0
        );
        assert!(b.prepare_next(&mut m).unwrap().is_none());
    }
    #[test]
    fn metrics_distinguish_open_silent_failed_and_nonzero_pcm() {
        let consumer = Arc::new(Mutex::new(None::<PcmConsumer>));
        let b = AudioBridge::with_provider(true, {
            let consumer = Arc::clone(&consumer);
            move |rx, _| {
                *consumer.lock().unwrap() = Some(rx);
                Ok(Box::new(TestSink(Arc::new(AtomicUsize::new(0)))))
            }
        });
        let mut r = StubRegistry::new();
        install(&mut r, b.clone());
        let mut m = mem();
        let id = configured(&mut r, &mut m);
        assert_eq!(b.metrics(), AudioMetrics::default());
        assert_eq!(dispatch(&mut r, &mut m, "AudioOutputUnitStart", &[id]), 0);
        let mut expected = AudioMetrics {
            endpoint_running: true,
            ..AudioMetrics::default()
        };
        assert_eq!(b.metrics(), expected);

        let c = b.prepare_next(&mut m).unwrap().unwrap();
        let n = c.args[4];
        b.finish(0, &mut m).unwrap();
        expected.enqueued_frames = n;
        assert_eq!(b.metrics(), expected);

        let c = b.prepare_next(&mut m).unwrap().unwrap();
        let ptr = m.read_u64(c.args[5] + 16).unwrap();
        m.write_u32(ptr, f32::NAN.to_bits()).unwrap();
        assert!(b.finish(0, &mut m).is_err());
        assert_eq!(b.metrics(), expected);

        let c = b.prepare_next(&mut m).unwrap().unwrap();
        let ptr = m.read_u64(c.args[5] + 16).unwrap();
        for (off, value) in [(0, 0.25f32), (4, -0.5), (8, -0.0), (12, 0.75)] {
            m.write_u32(ptr + off, value.to_bits()).unwrap();
        }
        b.finish(0, &mut m).unwrap();
        expected.enqueued_frames += n;
        expected.nonzero_frames = 2;
        expected.last_batch_nonzero_frames = 2;
        assert_eq!(b.metrics(), expected);

        assert_eq!(dispatch(&mut r, &mut m, "AudioOutputUnitStop", &[id]), 0);
        expected.endpoint_running = false;
        expected.last_batch_nonzero_frames = 0;
        assert_eq!(b.metrics(), expected);
    }
    #[test]
    fn transport_trace_reports_separate_bounded_interval_deltas() {
        let start = Instant::now();
        let mut window = TransportWindow {
            since: start,
            previous: [20, 7, 11],
        };
        assert_eq!(
            window.interval(start + Duration::from_millis(999), [30, 8, 20]),
            None
        );
        assert_eq!(
            window.interval(start + Duration::from_secs(1), [31, 9, 21]),
            Some((1000, [11, 2, 10]))
        );
        assert_eq!(
            window.interval(start + Duration::from_secs(3), [32, 9, 22]),
            Some((2000, [1, 0, 1]))
        );
    }

    #[test]
    fn trace_budget_exhausts_without_wrapping_and_is_per_bridge() {
        let disabled = OutputTrace::new(false);
        assert!(!disabled.take_slot());
        let enabled = OutputTrace::new(true);
        assert!(enabled.take_slot());
        for _ in 1..TRACE_BUDGET {
            assert!(enabled.take_slot());
        }
        assert!(!enabled.take_slot());
        assert!(!enabled.take_slot());
        assert!(OutputTrace::new(true).take_slot());
    }
    #[test]
    fn set_stereo_layout_at_real_abi_size_then_configure_output() {
        let b = AudioBridge::with_provider(true, |_, _| panic!("test does not open audio"));
        let mut r = StubRegistry::new();
        install(&mut r, b);
        let mut m = mem();
        let c = dispatch(&mut r, &mut m, "AudioComponentFindNext", &[0, BASE]);
        assert_ne!(c, 0);
        assert_eq!(
            dispatch(&mut r, &mut m, "AudioComponentInstanceNew", &[c, BASE + 64]),
            0
        );
        let id = m.read_u64(BASE + 64).unwrap();
        m.write_u32(BASE + 256, (101u32 << 16) | 2).unwrap();
        assert_eq!(
            dispatch(
                &mut r,
                &mut m,
                "AudioUnitSetProperty",
                &[id, 19, 1, 0, BASE + 256, 32]
            ),
            0
        );
        m.write_u32(BASE + 304, 32).unwrap();
        assert_eq!(
            dispatch(
                &mut r,
                &mut m,
                "AudioUnitGetProperty",
                &[id, 19, 1, 0, BASE + 320, BASE + 304]
            ),
            0
        );
        assert_eq!(m.read_u32(BASE + 304).unwrap(), 32);
        assert_eq!(m.read_u32(BASE + 320).unwrap(), (101u32 << 16) | 2);

        m.write_u64(BASE + 80, BASE + 512).unwrap();
        m.write_u64(BASE + 88, 42).unwrap();
        assert_eq!(
            dispatch(
                &mut r,
                &mut m,
                "AudioUnitSetProperty",
                &[id, 23, 1, 0, BASE + 80, 16]
            ),
            0
        );
        assert_eq!(dispatch(&mut r, &mut m, "AudioUnitInitialize", &[id]), 0);
    }
    #[test]
    fn global_playback_render_callback_reaches_start_and_supplies_pcm() {
        let consumer = Arc::new(Mutex::new(None::<PcmConsumer>));
        let b = AudioBridge::with_provider(true, {
            let consumer = Arc::clone(&consumer);
            move |rx, _| {
                *consumer.lock().unwrap() = Some(rx);
                Ok(Box::new(TestSink(Arc::new(AtomicUsize::new(0)))))
            }
        });
        let mut r = StubRegistry::new();
        install(&mut r, b.clone());
        let mut m = mem();
        let c = dispatch(&mut r, &mut m, "AudioComponentFindNext", &[0, BASE]);
        assert_ne!(c, 0);
        assert_eq!(
            dispatch(&mut r, &mut m, "AudioComponentInstanceNew", &[c, BASE + 64]),
            0
        );
        let id = m.read_u64(BASE + 64).unwrap();
        m.write_u32(BASE + 256, (101u32 << 16) | 2).unwrap();
        assert_eq!(
            dispatch(
                &mut r,
                &mut m,
                "AudioUnitSetProperty",
                &[id, 19, 1, 0, BASE + 256, 32]
            ),
            0
        );
        m.write_u64(BASE + 80, BASE + 512).unwrap();
        m.write_u64(BASE + 88, 42).unwrap();
        let set = |r: &mut StubRegistry, m: &mut GuestMemory, scope, bus, len| {
            dispatch(
                r,
                m,
                "AudioUnitSetProperty",
                &[id, 23, scope, bus, BASE + 80, len],
            ) as u32 as i32
        };
        assert_eq!(set(&mut r, &mut m, 0, 0, 16), 0);
        assert_eq!(set(&mut r, &mut m, 0, 1, 16), -10877);
        assert_eq!(set(&mut r, &mut m, 1, 1, 16), -10877);
        assert_eq!(set(&mut r, &mut m, 2, 0, 16), -10866);
        assert_eq!(set(&mut r, &mut m, 0, 0, 4), -50);
        assert_eq!(dispatch(&mut r, &mut m, "AudioUnitInitialize", &[id]), 0);
        assert_eq!(dispatch(&mut r, &mut m, "AudioOutputUnitStart", &[id]), 0);
        let c = b.prepare_next(&mut m).unwrap().unwrap();
        assert_eq!((c.function, c.args[0], c.args[3]), (BASE + 512, 42, 0));
        let ptr = m.read_u64(c.args[5] + 16).unwrap();
        m.write_u32(ptr, 0.25f32.to_bits()).unwrap();
        b.finish(0, &mut m).unwrap();
        assert_eq!(b.metrics().nonzero_frames, 1);
        assert_eq!(dispatch(&mut r, &mut m, "AudioOutputUnitStop", &[id]), 0);
    }
    #[test]
    fn headless_probe_drains_a_bounded_pcm_ring_without_a_real_endpoint() {
        let b = AudioBridge::headless_probe();
        let mut r = StubRegistry::new();
        install(&mut r, b.clone());
        let mut m = mem();
        let id = configured(&mut r, &mut m);
        assert_eq!(dispatch(&mut r, &mut m, "AudioOutputUnitStart", &[id]), 0);
        assert!(!b.metrics().endpoint_running);
        for i in 0..4 {
            let c = b.prepare_next(&mut m).unwrap().unwrap();
            assert_eq!(c.args[4], DEVICE_FRAMES as u64);
            if i == 0 {
                let ptr = m.read_u64(c.args[5] + 16).unwrap();
                m.write_u32(ptr, 0.25f32.to_bits()).unwrap();
            }
            b.finish(0, &mut m).unwrap();
        }
        assert!(b.prepare_next(&mut m).unwrap().is_none());
        assert_eq!(b.metrics().enqueued_frames, RING_FRAMES as u64);
        assert_eq!(b.metrics().nonzero_frames, 1);
        assert!(!b.metrics().endpoint_running);
        b.advance_probe_tick();
        for _ in 0..2 {
            assert!(b.prepare_next(&mut m).unwrap().is_some());
            b.finish(0, &mut m).unwrap();
        }
        assert!(b.prepare_next(&mut m).unwrap().is_none());
        assert_eq!(dispatch(&mut r, &mut m, "AudioOutputUnitStop", &[id]), 0);
    }
}
