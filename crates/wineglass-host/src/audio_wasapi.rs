//! Experimental event-driven output for the shared Windows audio engine.

use crate::audio_output::{AudioOutputError, PcmConsumer, PullReport};

const MAX_ENDPOINT_FRAMES: u32 = 16_384;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Packet {
    Wait,
    Write(u32),
    Drained,
}

fn refill_floor(capacity: u32, rate: u32, period_100ns: i64) -> Result<u32, &'static str> {
    if capacity == 0 || capacity > MAX_ENDPOINT_FRAMES || rate == 0 || period_100ns <= 0 {
        return Err("invalid WASAPI buffer capacity or shared period");
    }
    let period = (period_100ns as u128 * u128::from(rate)).div_ceil(10_000_000);
    if period > u128::from(capacity) {
        return Err("WASAPI buffer cannot hold one shared engine period");
    }
    let period = period as u32;
    // Cover one default shared period plus half a period of late wakeup,
    // within the existing native buffer. This is a minimum *coverage* target,
    // not new staging: all available real PCM can still fill the buffer.
    Ok((period + period.div_ceil(2)).min(capacity))
}

fn packet_plan(
    capacity: u32,
    padding: u32,
    floor: u32,
    accepting: bool,
    queued: usize,
) -> Result<Packet, &'static str> {
    if capacity == 0
        || capacity > MAX_ENDPOINT_FRAMES
        || padding > capacity
        || floor == 0
        || floor > capacity
    {
        return Err("invalid WASAPI buffer capacity, padding or refill floor");
    }
    if !accepting && queued == 0 && padding == 0 {
        return Ok(Packet::Drained);
    }
    let free = capacity - padding;
    let real_frames = (free as usize).min(queued) as u32;
    let frames = if accepting {
        // Do not commit missing PCM beyond the permitted next-event safety
        // coverage while existing already-queued audio can play. Nothing
        // waits for a full packet when real PCM is available. If more source
        // arrives before GetBuffer/read, it can replace the planned silence.
        real_frames.max(floor.saturating_sub(padding))
    } else {
        real_frames
    };
    Ok(if frames == 0 {
        Packet::Wait
    } else {
        Packet::Write(frames)
    })
}

fn consume_packet(
    input: &mut PcmConsumer,
    scratch: &mut [f32],
    frames: u32,
) -> Result<PullReport, AudioOutputError> {
    let count = frames as usize * usize::from(input.format().channels());
    input.read_into(&mut scratch[..count])
}

fn clock_elapsed_ms(from: u64, to: u64, frequency: u64) -> Option<u64> {
    let ticks = u128::from(to.checked_sub(from)?);
    let millis = (ticks * 1000).checked_div(u128::from(frequency))?;
    u64::try_from(millis).ok()
}

use std::{
    ffi::c_void,
    fmt, ptr,
    sync::{
        atomic::{AtomicU8, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
        Arc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use windows::{
    core::{Error as WinError, Result as WinResult},
    Win32::{
        Foundation::HANDLE,
        Media::Audio::{
            eMultimedia, eRender, IAudioClient, IAudioClock, IAudioRenderClient,
            IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
            AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            WAVEFORMATEX,
        },
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, CLSCTX_INPROC_SERVER,
            COINIT_MULTITHREADED,
        },
    },
};

const WORKER_DEADLINE: Duration = Duration::from_secs(3);
const DRAIN_LIMIT: Duration = Duration::from_millis(250);
const RUN: u8 = 0;
const STOP: u8 = 1;
const ABORT: u8 = 2;

#[derive(Clone, Debug)]
pub enum WasapiError {
    Windows { operation: &'static str, code: u32 },
    Pcm(AudioOutputError),
    Invalid(&'static str),
    Spawn,
    WorkerLost,
    StartupTimeout,
    DrainTimeout,
    ShutdownTimeout,
}

impl fmt::Display for WasapiError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Windows { operation, code } => write!(out, "{operation}: 0x{code:08x}"),
            Self::Pcm(error) => write!(out, "PCM transport: {error}"),
            Self::Invalid(reason) => out.write_str(reason),
            Self::Spawn => out.write_str("unable to start audio worker"),
            Self::WorkerLost => out.write_str("audio worker exited unexpectedly"),
            Self::StartupTimeout => out.write_str("device startup deadline expired"),
            Self::DrainTimeout => out.write_str("device drain deadline expired"),
            Self::ShutdownTimeout => out.write_str("device shutdown deadline expired"),
        }
    }
}

impl std::error::Error for WasapiError {}

fn win<T>(operation: &'static str, result: WinResult<T>) -> Result<T, WasapiError> {
    result.map_err(|error: WinError| WasapiError::Windows {
        operation,
        code: error.code().0 as u32,
    })
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateEventW(
        attr: *const c_void,
        manual: i32,
        initial: i32,
        name: *const u16,
    ) -> *mut c_void;
    fn SetEvent(event: *mut c_void) -> i32;
    fn CloseHandle(event: *mut c_void) -> i32;
    fn WaitForMultipleObjects(n: u32, handles: *const *mut c_void, all: i32, ms: u32) -> u32;
}

struct Event(usize);

impl Event {
    fn open() -> Result<Self, WasapiError> {
        // SAFETY: unnamed auto-reset event, initially nonsignaled.
        let raw = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        if raw.is_null() {
            Err(win32_error("CreateEventW"))
        } else {
            Ok(Self(raw as usize))
        }
    }

    fn set(&self) {
        // SAFETY: the owner keeps the event handle alive.
        unsafe { SetEvent(self.0 as *mut c_void) };
    }

    fn wait_pair(control: &Self, render: &Self) -> Result<(), WasapiError> {
        let handles = [control.0 as *mut c_void, render.0 as *mut c_void];
        // SAFETY: both owned handles remain live. Either event can wake us.
        // A sparse time-out only makes cancellation/device failures bounded;
        // it does not prescribe the normal render period.
        match unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, 100) } {
            0 | 1 | 258 => Ok(()),
            _ => Err(win32_error("WaitForMultipleObjects")),
        }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: last owner closes exactly one live handle.
        unsafe { CloseHandle(self.0 as *mut c_void) };
    }
}

fn win32_error(operation: &'static str) -> WasapiError {
    WasapiError::Windows {
        operation,
        code: std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32,
    }
}

struct ComApartment;

impl ComApartment {
    fn enter() -> Result<Self, WasapiError> {
        // SAFETY: on a dedicated new worker; COM pointers never leave it.
        win("CoInitializeEx", unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
        })?;
        Ok(Self)
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: paired with the successful initialization on this thread,
        // after dropping the COM render/client/clock interfaces.
        unsafe { CoUninitialize() };
    }
}

struct Endpoint {
    render: IAudioRenderClient,
    clock: Option<(IAudioClock, u64)>,
    client: IAudioClient,
    capacity: u32,
    refill_floor: u32,
    scratch: Vec<f32>,
}

fn client_format(input: &PcmConsumer) -> WAVEFORMATEX {
    let pcm = input.format();
    let block = pcm.channels() * 4;
    WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: pcm.channels(),
        nSamplesPerSec: pcm.sample_rate(),
        nAvgBytesPerSec: pcm.sample_rate() * u32::from(block),
        nBlockAlign: block,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

impl Endpoint {
    fn open(input: &PcmConsumer, render_event: &Event) -> Result<Self, WasapiError> {
        // SAFETY: worker apartment is initialized. Only select the current
        // default render endpoint; this does not change any endpoint setting.
        let enumerator: IMMDeviceEnumerator = win("MMDeviceEnumerator", unsafe {
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)
        })?;
        let endpoint = win("GetDefaultAudioEndpoint(render)", unsafe {
            enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)
        })?;
        let client: IAudioClient = win("IMMDevice::Activate(IAudioClient)", unsafe {
            endpoint.Activate(CLSCTX_ALL, None)
        })?;
        let format = client_format(input);
        let mut period = 0i64;
        win("GetDevicePeriod", unsafe {
            client.GetDevicePeriod(Some(&mut period), None)
        })?;
        // Shared mode keeps the user's endpoint mix format; the documented
        // system converter accepts our own guest PCM format. Both duration
        // and periodicity zero let the engine negotiate its normal low buffer.
        let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        win("IAudioClient::Initialize(shared event)", unsafe {
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &format, None)
        })?;
        win("IAudioClient::SetEventHandle", unsafe {
            client.SetEventHandle(HANDLE(render_event.0 as isize))
        })?;
        let capacity = win("IAudioClient::GetBufferSize", unsafe {
            client.GetBufferSize()
        })?;
        if !(1..=MAX_ENDPOINT_FRAMES).contains(&capacity) {
            return Err(WasapiError::Invalid(
                "shared endpoint returned a buffer beyond the supported bound",
            ));
        }
        let refill_floor = refill_floor(capacity, input.format().sample_rate(), period)
            .map_err(WasapiError::Invalid)?;
        let render = win("GetService(IAudioRenderClient)", unsafe {
            client.GetService()
        })?;
        let clock = unsafe { client.GetService::<IAudioClock>() }
            .ok()
            .and_then(|clock| {
                let frequency = unsafe { clock.GetFrequency() }.ok()?;
                (frequency != 0).then_some((clock, frequency))
            });
        eprintln!(
            "[wineglass:audio] WASAPI shared/event default_period_us={} endpoint_frames={capacity} refill_floor_frames={refill_floor} pcm_rate={} channels={}",
            period / 10, input.format().sample_rate(), input.format().channels(),
        );
        let scratch = vec![0.0; capacity as usize * usize::from(input.format().channels())];
        Ok(Self {
            render,
            clock,
            client,
            capacity,
            refill_floor,
            scratch,
        })
    }

    fn padding(&self) -> Result<u32, WasapiError> {
        win("IAudioClient::GetCurrentPadding", unsafe {
            self.client.GetCurrentPadding()
        })
    }

    fn submit(&mut self, input: &mut PcmConsumer, frames: u32) -> Result<PullReport, WasapiError> {
        // SAFETY: frames comes from current endpoint free space; COM owns a
        // writable packet until its paired ReleaseBuffer on this thread.
        let out = win("IAudioRenderClient::GetBuffer", unsafe {
            self.render.GetBuffer(frames)
        })?;
        if out.is_null() {
            let _ = unsafe { self.render.ReleaseBuffer(0, 0) };
            return Err(WasapiError::Invalid("endpoint gave no render packet"));
        }
        let pull = match consume_packet(input, &mut self.scratch, frames) {
            Ok(pull) => pull,
            Err(error) => {
                let _ = unsafe { self.render.ReleaseBuffer(0, 0) };
                return Err(WasapiError::Pcm(error));
            }
        };
        let flags = if pull.read_frames == 0 {
            AUDCLNT_BUFFERFLAGS_SILENT.0 as u32
        } else {
            let bytes = frames as usize * usize::from(input.format().channels()) * size_of::<f32>();
            // SAFETY: copy exactly the checked interleaved Float32 payload,
            // including any initialized zero suffix; don't borrow raw Float32
            // values from potentially uninitialized Windows memory.
            unsafe { ptr::copy_nonoverlapping(self.scratch.as_ptr().cast::<u8>(), out, bytes) };
            0
        };
        win("IAudioRenderClient::ReleaseBuffer", unsafe {
            self.render.ReleaseBuffer(frames, flags)
        })?;
        Ok(pull)
    }

    fn clock(&self) -> Option<(u64, u64)> {
        let (clock, frequency) = self.clock.as_ref()?;
        let mut ticks = 0;
        unsafe { clock.GetPosition(&mut ticks, None) }.ok()?;
        Some((ticks, *frequency))
    }
}

struct Trace {
    remaining: u8,
    at: Instant,
    start_clock: Option<(u64, u64)>,
    submitted: usize,
    underrun: usize,
}

impl Trace {
    fn start(endpoint: &Endpoint) -> Self {
        let enabled = std::env::var("WINEGLASS_AUDIO_TRACE").as_deref() == Ok("1");
        Self {
            remaining: if enabled { 16 } else { 0 },
            at: Instant::now(),
            start_clock: if enabled { endpoint.clock() } else { None },
            submitted: 0,
            underrun: 0,
        }
    }

    fn record(&mut self, endpoint: &Endpoint, padding: u32, report: PullReport) {
        if self.remaining == 0 {
            return;
        }
        self.submitted += report.read_frames + report.silence_frames;
        self.underrun += report.silence_frames;
        let elapsed = self.at.elapsed();
        if elapsed < Duration::from_secs(1) {
            return;
        }
        let current = endpoint.clock();
        let clock_ms = self
            .start_clock
            .zip(current)
            .and_then(|((from, a), (to, b))| {
                (a == b).then(|| clock_elapsed_ms(from, to, a)).flatten()
            });
        let (submitted, padded) = (self.submitted, self.underrun);
        eprintln!(
            "[wineglass:audio] WASAPI elapsed_ms={} submitted_frames={submitted} padded_frames={padded} endpoint_padding_frames={padding} device_clock_ms={clock_ms:?}",
            elapsed.as_millis(),
        );
        self.at = Instant::now();
        self.start_clock = current;
        self.submitted = 0;
        self.underrun = 0;
        self.remaining -= 1;
    }
}

fn pump(
    endpoint: &mut Endpoint,
    input: &mut PcmConsumer,
    control: &Event,
    render: &Event,
    request: &AtomicU8,
) -> Result<(), WasapiError> {
    let mut trace = Trace::start(endpoint);
    let mut drain_start = None::<Instant>;
    loop {
        let command = request.load(Ordering::Acquire);
        if command == ABORT {
            return Ok(());
        }
        let accepting = command == RUN && input.producer_open();
        if !accepting && drain_start.get_or_insert_with(Instant::now).elapsed() >= DRAIN_LIMIT {
            return Err(WasapiError::DrainTimeout);
        }
        let padding = endpoint.padding()?;
        let demand = packet_plan(
            endpoint.capacity,
            padding,
            endpoint.refill_floor,
            accepting,
            input.available_frames(),
        )
        .map_err(WasapiError::Invalid)?;
        let report = match demand {
            Packet::Drained => return Ok(()),
            Packet::Wait => PullReport::default(),
            Packet::Write(frames) => endpoint.submit(input, frames)?,
        };
        trace.record(endpoint, padding, report);
        Event::wait_pair(control, render)?;
    }
}

/// A dedicated shared-mode output worker. It never calls into the guest.
pub struct WasapiOutput {
    request: Arc<AtomicU8>,
    control: Arc<Event>,
    done: Receiver<Result<(), WasapiError>>,
    worker: JoinHandle<()>,
}

impl WasapiOutput {
    pub fn start(mut input: PcmConsumer) -> Result<Self, WasapiError> {
        if !input.producer_open() {
            return Err(WasapiError::Invalid("no live PCM producer"));
        }
        let control = Arc::new(Event::open()?);
        let request = Arc::new(AtomicU8::new(RUN));
        let wake = control.clone();
        let command = request.clone();
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (done_tx, done) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("wineglass-wasapi".into())
            .spawn(move || {
                // Retain every COM object and render event on the dedicated worker.
                let mut reported = false;
                let result = (|| {
                    if command.load(Ordering::Acquire) != RUN {
                        return Err(WasapiError::Invalid("output startup was cancelled"));
                    }
                    let _com = ComApartment::enter()?;
                    let render = Event::open()?;
                    let mut endpoint = Endpoint::open(&input, &render)?;
                    if command.load(Ordering::Acquire) != RUN || !input.producer_open() {
                        return Err(WasapiError::Invalid("output startup was cancelled"));
                    }
                    // Prime bounded playback coverage once, then use the
                    // engine's render event plus live available frames.
                    let demand = packet_plan(
                        endpoint.capacity,
                        endpoint.padding()?,
                        endpoint.refill_floor,
                        true,
                        input.available_frames(),
                    )
                    .map_err(WasapiError::Invalid)?;
                    if let Packet::Write(frames) = demand {
                        endpoint.submit(&mut input, frames)?;
                    }
                    win("IAudioClient::Start", unsafe { endpoint.client.Start() })?;
                    let run_result = if started_tx.send(Ok(())).is_ok() {
                        reported = true;
                        pump(&mut endpoint, &mut input, &wake, &render, &command)
                    } else {
                        Ok(())
                    };
                    let stop_result = win("IAudioClient::Stop", unsafe { endpoint.client.Stop() });
                    run_result.and(stop_result)
                })();
                if let Err(error) = &result {
                    if reported {
                        eprintln!("[wineglass:audio] WASAPI worker stopped: {error}");
                    } else {
                        let _ = started_tx.send(Err(error.clone()));
                    }
                }
                let _ = done_tx.send(result);
            })
            .map_err(|_| WasapiError::Spawn)?;
        let output = Self {
            request,
            control,
            done,
            worker,
        };
        match started_rx.recv_timeout(WORKER_DEADLINE) {
            Ok(Ok(())) => Ok(output),
            Ok(Err(error)) => Err(error),
            Err(RecvTimeoutError::Timeout) => Err(WasapiError::StartupTimeout),
            Err(RecvTimeoutError::Disconnected) => Err(WasapiError::WorkerLost),
        }
    }

    pub fn is_running(&self) -> bool {
        !self.worker.is_finished()
    }

    pub fn stop(self) -> Result<(), WasapiError> {
        self.request.store(STOP, Ordering::Release);
        self.control.set();
        match self.done.recv_timeout(WORKER_DEADLINE) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => Err(WasapiError::ShutdownTimeout),
            Err(RecvTimeoutError::Disconnected) => Err(WasapiError::WorkerLost),
        }
    }
}

impl Drop for WasapiOutput {
    fn drop(&mut self) {
        self.request.store(ABORT, Ordering::Release);
        self.control.set();
        // Detach if a faulting driver call has not returned; the worker owns
        // all endpoint objects/events and does not outlive their storage.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_output::{pcm_ring, PcmFormat};

    #[test]
    fn variable_period_follows_padding_and_drain_never_primes_silence() {
        assert_eq!(packet_plan(441, 441, 331, true, 900), Ok(Packet::Wait));
        assert_eq!(packet_plan(441, 241, 331, true, 1), Ok(Packet::Write(90)));
        assert_eq!(packet_plan(512, 16, 331, true, 0), Ok(Packet::Write(315)));
        assert_eq!(packet_plan(441, 77, 331, false, 3), Ok(Packet::Write(3)));
        assert_eq!(packet_plan(441, 3, 331, false, 0), Ok(Packet::Wait));
        assert_eq!(packet_plan(441, 0, 331, false, 0), Ok(Packet::Drained));
        assert!(packet_plan(441, 442, 331, true, 0).is_err());
        assert!(packet_plan(MAX_ENDPOINT_FRAMES + 1, 0, 331, true, 0).is_err());
        assert_eq!(refill_floor(512, 44_100, 100_000), Ok(512));
        assert!(refill_floor(400, 44_100, 100_000).is_err());
        assert!(refill_floor(512, 44_100, 0).is_err());
    }

    #[test]
    fn modeled_44k1_device_uses_actual_period_and_classifies_silence() {
        let (mut producer, mut input) = pcm_ring(PcmFormat::new(44_100, 2).unwrap(), 1024).unwrap();
        let data = [0.20f32; 882];
        let mut packet = [1.0; 882];
        let mut guest_frames = 0;
        for _ in 0..100 {
            assert_eq!(producer.try_push(&data).unwrap().written_frames, 441);
            let plan = packet_plan(441, 0, 441, input.producer_open(), input.available_frames());
            let Ok(Packet::Write(n)) = plan else {
                panic!("{plan:?}")
            };
            let report = consume_packet(&mut input, &mut packet, n).unwrap();
            assert_eq!(report.silence_frames, 0);
            assert_eq!(packet, data);
            guest_frames += report.read_frames;
        }
        assert_eq!(guest_frames, 44_100);

        producer.try_push(&[0., 0.]).unwrap();
        let report = consume_packet(&mut input, &mut packet, 441).unwrap();
        assert_eq!((report.read_frames, report.silence_frames), (1, 440));
        assert_eq!(producer.diagnostics().underrun_frames(), 440);
        producer.try_push(&[0.4, -0.5]).unwrap();
        drop(producer);
        assert_eq!(
            packet_plan(441, 0, 441, input.producer_open(), input.available_frames()),
            Ok(Packet::Write(1))
        );
        assert_eq!(
            consume_packet(&mut input, &mut packet, 1)
                .unwrap()
                .silence_frames,
            0
        );
        assert_eq!(&packet[..2], &[0.4, -0.5]);
        assert_eq!(
            packet_plan(441, 0, 441, input.producer_open(), input.available_frames()),
            Ok(Packet::Drained)
        );
    }

    #[test]
    fn client_format_preserves_44k1_float32_stereo_without_touching_device_settings() {
        let (_, input) = pcm_ring(PcmFormat::new(44_100, 2).unwrap(), 1024).unwrap();
        let fmt = client_format(&input);
        let wire = (
            fmt.wFormatTag,
            fmt.nChannels,
            fmt.nSamplesPerSec,
            fmt.nAvgBytesPerSec,
            fmt.nBlockAlign,
            fmt.wBitsPerSample,
            fmt.cbSize,
        );
        assert_eq!(wire, (3, 2, 44_100, 352_800, 8, 32, 0));
        assert_eq!(size_of::<WAVEFORMATEX>(), 18);
    }

    #[test]
    fn short_source_gap_can_recover_before_playback_without_expanding_buffer() {
        // Observed at 44.1kHz: period=441, buffer=1036, current padding=595.
        // Allow up to another half period of host wake jitter (~5ms).
        let capacity = 1036;
        let floor = refill_floor(capacity, 44_100, 100_000).unwrap();
        assert_eq!(floor, 662);
        let mut padding = 595;
        let (mut producer, mut input) = pcm_ring(PcmFormat::new(44_100, 2).unwrap(), 1024).unwrap();
        let data = [0.25f32; 2 * 768];
        let mut scratch = vec![0.0; 2 * capacity as usize];

        producer.try_push(&data[..2 * 142]).unwrap();
        let plan = packet_plan(capacity, padding, floor, true, input.available_frames());
        assert_eq!(plan, Ok(Packet::Write(142)));
        let Packet::Write(n) = plan.unwrap() else {
            unreachable!()
        };
        assert_eq!(
            consume_packet(&mut input, &mut scratch, n)
                .unwrap()
                .silence_frames,
            0
        );
        padding += n;
        assert!(padding <= capacity);
        padding -= 441 + 221; // a deliberately late but modeled callback

        // Data arriving before the next wake fill the hole with real PCM,
        // instead of playing an irrevocable 299-frame silent suffix.
        producer.try_push(&data).unwrap();
        let plan = packet_plan(capacity, padding, floor, true, input.available_frames());
        assert_eq!(plan, Ok(Packet::Write(768)));
        let Packet::Write(n) = plan.unwrap() else {
            unreachable!()
        };
        assert_eq!(
            consume_packet(&mut input, &mut scratch, n)
                .unwrap()
                .silence_frames,
            0
        );
        assert!(padding + n <= capacity);
        assert_eq!(producer.diagnostics().underrun_frames(), 0);

        // A truly empty source must still cover the same next period and
        // jitter, inserting only the genuinely needed silence.
        let empty = packet_plan(capacity, 595, floor, true, input.available_frames());
        assert_eq!(empty, Ok(Packet::Write(67)));
        let Packet::Write(n) = empty.unwrap() else {
            unreachable!()
        };
        assert_eq!(
            consume_packet(&mut input, &mut scratch, n)
                .unwrap()
                .silence_frames,
            67
        );
        assert_eq!(producer.diagnostics().underrun_frames(), 67);
    }

    #[test]
    fn device_clock_units_are_not_assumed_to_be_frames() {
        assert_eq!(clock_elapsed_ms(42, 48_042, 48_000), Some(1000));
        assert_eq!(clock_elapsed_ms(12, 10_000_012, 10_000_000), Some(1000));
        assert_eq!(clock_elapsed_ms(5, 6, 0), None);
        assert_eq!(clock_elapsed_ms(5, 1, 10), None);
        assert_eq!(clock_elapsed_ms(0, u64::MAX, 1), None);
    }
}
