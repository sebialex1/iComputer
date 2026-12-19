//! Windows waveform output for the interleaved Float32 ring.
//! This module opens an endpoint only through WindowsPcmOutput::start.
use crate::audio_output::{AudioOutputError, PcmConsumer};
use std::fmt;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WindowsAudioError {
    UnsupportedPlatform,
    BufferFrames(usize),
    ProducerClosed,
    Pcm(AudioOutputError),
    WorkerSpawn(String),
    WorkerLost,
    StartupTimeout,
    ShutdownTimeout,
    WinMm { operation: &'static str, code: u32 },
    Win32 { operation: &'static str, code: u32 },
}

impl fmt::Display for WindowsAudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedPlatform => write!(f, "WinMM playback is only available on Windows"),
            Self::BufferFrames(n) => write!(f, "WinMM buffer needs 64..=4096 frames, got {n}"),
            Self::ProducerClosed => write!(f, "the guest PCM producer is closed"),
            Self::Pcm(err) => write!(f, "WinMM PCM read: {err}"),
            Self::WorkerSpawn(err) => write!(f, "could not start WinMM worker: {err}"),
            Self::WorkerLost => write!(f, "WinMM worker exited unexpectedly"),
            Self::StartupTimeout => write!(f, "WinMM output did not start before the deadline"),
            Self::ShutdownTimeout => write!(f, "WinMM output did not stop before the deadline"),
            Self::WinMm { operation, code } => {
                write!(f, "{operation} failed with WinMM code {code}")
            }
            Self::Win32 { operation, code } => {
                write!(f, "{operation} failed with Windows code {code}")
            }
        }
    }
}

impl std::error::Error for WindowsAudioError {}

/// Owns the signal and status for one Windows output worker.
/// A successful start proves endpoint submission, not that the input was audible.
pub struct WindowsPcmOutput {
    _private: (),
    #[cfg(windows)]
    worker: winmm::Worker,
}

impl WindowsPcmOutput {
    /// Open the default WinMM output at the ring's rate and channel count.
    /// No system volume changes, resampling, input-device access, or fake sink.
    pub fn start(
        consumer: PcmConsumer,
        frames_per_buffer: usize,
    ) -> Result<Self, WindowsAudioError> {
        #[cfg(windows)]
        {
            let worker = winmm::Worker::start(consumer, frames_per_buffer)?;
            Ok(Self {
                _private: (),
                worker,
            })
        }
        #[cfg(not(windows))]
        {
            let _ = (consumer, frames_per_buffer);
            Err(WindowsAudioError::UnsupportedPlatform)
        }
    }

    pub fn is_running(&self) -> bool {
        #[cfg(windows)]
        {
            self.worker.is_running()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// Request reset/close and wait a bounded time for the worker result.
    /// Dropping instead requests the same stop without waiting for a driver.
    pub fn stop(self) -> Result<(), WindowsAudioError> {
        #[cfg(windows)]
        {
            self.worker.stop()
        }
        #[cfg(not(windows))]
        {
            Err(WindowsAudioError::UnsupportedPlatform)
        }
    }
}

#[cfg(windows)]
mod winmm {
    use super::*;
    use crate::audio_output::PcmFormat;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    const WAVE_MAPPER: u32 = u32::MAX;
    const WAVE_FORMAT_PCM: u16 = 1;
    const CALLBACK_FUNCTION: u32 = 0x0003_0000;
    const WOM_DONE: u32 = 0x03bd;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    // Not a refill timer. A fallback lets us notice a disconnected producer or
    // retry observing completions even if notification delivery is impaired.
    const FALLBACK_WAIT_MS: u32 = 100;
    const WAVERR_STILLPLAYING: u32 = 33;
    const BUFFER_COUNT: usize = 3;
    const DRIVER_DEADLINE: Duration = Duration::from_secs(3);

    type WaveOut = *mut c_void;
    type MmResult = u32;

    // WAVEFORMATEX is packed in the Windows SDK, including its 18-byte size.
    #[repr(C, packed)]
    struct WaveFormat {
        format_tag: u16,
        channels: u16,
        samples_per_second: u32,
        average_bytes_per_second: u32,
        block_align: u16,
        bits_per_sample: u16,
        extra_size: u16,
    }

    #[repr(C)]
    struct WaveHeader {
        data: *mut i8,
        buffer_length: u32,
        bytes_recorded: u32,
        user: usize,
        flags: u32,
        loops: u32,
        next: *mut WaveHeader,
        reserved: usize,
    }

    #[link(name = "winmm")]
    extern "system" {
        fn waveOutOpen(
            output: *mut WaveOut,
            device_id: u32,
            format: *const WaveFormat,
            callback: usize,
            instance: usize,
            flags: u32,
        ) -> MmResult;
        fn waveOutPrepareHeader(output: WaveOut, hdr: *mut WaveHeader, len: u32) -> MmResult;
        fn waveOutWrite(output: WaveOut, hdr: *mut WaveHeader, len: u32) -> MmResult;
        fn waveOutUnprepareHeader(output: WaveOut, hdr: *mut WaveHeader, len: u32) -> MmResult;
        fn waveOutReset(output: WaveOut) -> MmResult;
        fn waveOutClose(output: WaveOut) -> MmResult;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateEventW(
            attributes: *const c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn SetEvent(handle: *mut c_void) -> i32;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    fn windows_error(operation: &'static str) -> WindowsAudioError {
        WindowsAudioError::Win32 {
            operation,
            code: std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32,
        }
    }

    // Windows event handles are process-wide; store the handle value so a
    // worker and its stop request can signal the same owned object.
    struct WakeEvent(usize);

    impl WakeEvent {
        fn new() -> Result<Self, WindowsAudioError> {
            // SAFETY: unnamed auto-reset event, initially nonsignaled.
            let handle = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
            if handle.is_null() {
                Err(windows_error("CreateEventW"))
            } else {
                Ok(Self(handle as usize))
            }
        }

        fn signal(&self) {
            // SAFETY: a reference keeps the handle live. The fallback handles
            // an impaired signal without logging from the driver callback.
            unsafe { SetEvent(self.0 as *mut c_void) };
        }

        fn wait(&self, ms: u32) -> Result<bool, WindowsAudioError> {
            // SAFETY: the handle stays open for this entire wait.
            match unsafe { WaitForSingleObject(self.0 as *mut c_void, ms) } {
                WAIT_OBJECT_0 => Ok(true),
                WAIT_TIMEOUT => Ok(false),
                _ => Err(windows_error("WaitForSingleObject")),
            }
        }
    }

    impl Drop for WakeEvent {
        fn drop(&mut self) {
            // SAFETY: the last owner closes this event exactly once.
            unsafe { CloseHandle(self.0 as *mut c_void) };
        }
    }

    struct Completion {
        // Identities only, never dereferenced by the driver callback.
        headers: [usize; BUFFER_COUNT],
        ready: AtomicU8,
        wake: Arc<WakeEvent>,
    }

    impl Completion {
        fn new(headers: [usize; BUFFER_COUNT], wake: Arc<WakeEvent>) -> Self {
            Self {
                headers,
                ready: AtomicU8::new(0),
                wake,
            }
        }

        fn take(&self) -> u8 {
            self.ready.swap(0, Ordering::AcqRel)
        }
    }

    // Microsoft documents that WOM_DONE returns this specific WAVEHDR and
    // permits SetEvent in waveOutProc. Do not call WinMM, allocate, wait, log,
    // invoke guest code, or dereference a header here.
    unsafe extern "system" fn output_callback(
        _device: WaveOut,
        message: u32,
        instance: usize,
        header: usize,
        _reserved: usize,
    ) {
        if message != WOM_DONE || instance == 0 {
            return;
        }
        // SAFETY: this is the pointer supplied to waveOutOpen. The device
        // retains it through successful close (and leaks on failed close).
        let completion = unsafe { &*(instance as *const Completion) };
        if let Some(slot) = completion.headers.iter().position(|&id| id == header) {
            completion.ready.fetch_or(1 << slot, Ordering::Release);
            completion.wake.signal();
        }
    }

    fn result(operation: &'static str, code: MmResult) -> Result<(), WindowsAudioError> {
        if code == 0 {
            Ok(())
        } else {
            Err(WindowsAudioError::WinMm { operation, code })
        }
    }

    fn format_for(format: PcmFormat) -> WaveFormat {
        let block_align = format.channels() * 2;
        WaveFormat {
            format_tag: WAVE_FORMAT_PCM,
            channels: format.channels(),
            samples_per_second: format.sample_rate(),
            average_bytes_per_second: format.sample_rate() * u32::from(block_align),
            block_align,
            bits_per_sample: 16,
            extra_size: 0,
        }
    }

    fn pcm16(value: f32) -> i16 {
        let value = if value.is_finite() {
            value.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        (value * if value < 0.0 { 32768.0 } else { 32767.0 }).round() as i16
    }

    struct Slot {
        // Raw Boxes keep addresses stable and avoid creating Rust references to
        // a header WinMM may mutate asynchronously. Only the device thread uses
        // these pointers. Reclaim both only after unprepare returns success.
        data: *mut [i16],
        header: *mut WaveHeader,
        prepared: bool,
        samples: usize,
    }

    impl Slot {
        fn new(samples: usize) -> Self {
            let data = Box::into_raw(vec![0i16; samples].into_boxed_slice());
            let header = Box::into_raw(Box::new(Self::make_header(data, samples)));
            Self {
                data,
                header,
                prepared: false,
                samples,
            }
        }

        fn make_header(data: *mut [i16], samples: usize) -> WaveHeader {
            WaveHeader {
                data: data as *mut i16 as *mut i8,
                buffer_length: (samples * size_of::<i16>()) as u32,
                bytes_recorded: 0,
                user: 0,
                flags: 0,
                loops: 0,
                next: ptr::null_mut(),
                reserved: 0,
            }
        }

        fn queue(&mut self, device: WaveOut, pcm: &[f32]) -> Result<(), WindowsAudioError> {
            assert!(!self.prepared);
            assert_eq!(pcm.len(), self.samples);
            // SAFETY: successful unprepare (or no previous prepare) establishes
            // that WinMM cannot access these allocations now.
            unsafe {
                for (dst, src) in (&mut *self.data).iter_mut().zip(pcm) {
                    *dst = pcm16(*src);
                }
                self.header
                    .write(Self::make_header(self.data, self.samples));
                result(
                    "waveOutPrepareHeader",
                    waveOutPrepareHeader(device, self.header, size_of::<WaveHeader>() as u32),
                )?;
                self.prepared = true;
                result(
                    "waveOutWrite",
                    waveOutWrite(device, self.header, size_of::<WaveHeader>() as u32),
                )
            }
        }

        fn release_when(
            &mut self,
            unprepare: impl FnOnce(*mut WaveHeader) -> MmResult,
        ) -> Result<bool, WindowsAudioError> {
            if !self.prepared {
                return Ok(true);
            }
            let code = unprepare(self.header);
            if code == WAVERR_STILLPLAYING {
                return Ok(false);
            }
            result("waveOutUnprepareHeader", code)?;
            self.prepared = false;
            Ok(true)
        }

        fn release(&mut self, device: WaveOut) -> Result<bool, WindowsAudioError> {
            // SAFETY: this header was prepared on this device and its backing
            // memory stays pinned. STILLPLAYING means keep both allocations.
            self.release_when(|header| unsafe {
                waveOutUnprepareHeader(device, header, size_of::<WaveHeader>() as u32)
            })
        }
    }

    impl Drop for Slot {
        fn drop(&mut self) {
            if !self.prepared {
                // SAFETY: they came from Box::into_raw and WinMM no longer owns
                // access. If a failed driver refuses unprepare, intentionally
                // leak this *bounded* slot instead of releasing live DMA data.
                unsafe {
                    drop(Box::from_raw(self.header));
                    drop(Box::from_raw(self.data));
                }
            }
        }
    }

    struct Device {
        handle: WaveOut,
        slots: [Slot; BUFFER_COUNT],
        pending: u8,
        completion: Option<Arc<Completion>>,
    }

    impl Device {
        fn open(
            format: PcmFormat,
            samples: usize,
            wake: Arc<WakeEvent>,
        ) -> Result<Self, WindowsAudioError> {
            let mut handle = ptr::null_mut();
            let wave = format_for(format);
            let slots: [Slot; BUFFER_COUNT] = std::array::from_fn(|_| Slot::new(samples));
            let completion = Arc::new(Completion::new(
                std::array::from_fn(|i| slots[i].header as usize),
                wake,
            ));
            // SAFETY: pointers and descriptor are initialized; the
            // shared instance and raw headers are pinned until the device closes.
            let code = unsafe {
                waveOutOpen(
                    &mut handle,
                    WAVE_MAPPER,
                    &wave,
                    output_callback as *const () as usize,
                    Arc::as_ptr(&completion) as usize,
                    CALLBACK_FUNCTION,
                )
            };
            result("waveOutOpen", code)?;
            if handle.is_null() {
                return Err(WindowsAudioError::WinMm {
                    operation: "waveOutOpen returned a null handle",
                    code: 0,
                });
            }
            Ok(Self {
                handle,
                slots,
                pending: 0,
                completion: Some(completion),
            })
        }

        fn pump(
            &mut self,
            input: &mut PcmConsumer,
            pcm: &mut [f32],
        ) -> Result<(), WindowsAudioError> {
            let ready = self.completion.as_ref().unwrap().take();
            for (i, slot) in self.slots.iter_mut().enumerate() {
                let bit = 1 << i;
                if self.pending & bit != 0 {
                    if ready & bit == 0 {
                        continue;
                    }
                    if !slot.release(self.handle)? {
                        // A returned slot must no longer belong to the driver.
                        // Fail rather than recycle or overwrite pinned storage.
                        return Err(WindowsAudioError::WinMm {
                            operation: "waveOutUnprepareHeader after WOM_DONE",
                            code: WAVERR_STILLPLAYING,
                        });
                    }
                    self.pending &= !bit;
                }
                if input.producer_open() || input.available_frames() != 0 {
                    input.read_into(pcm).map_err(WindowsAudioError::Pcm)?;
                    slot.queue(self.handle, pcm)?;
                    self.pending |= bit;
                }
            }
            Ok(())
        }

        fn shutdown(&mut self) -> Result<(), WindowsAudioError> {
            let handle = self.handle;
            if handle.is_null() {
                return Ok(());
            }
            // Prevent double close even when a device reports an error.
            self.handle = ptr::null_mut();
            // SAFETY: only this worker owns the open device handle.
            let mut first = result("waveOutReset", unsafe { waveOutReset(handle) }).err();
            for slot in &mut self.slots {
                let error = match slot.release(handle) {
                    Ok(true) => None,
                    Ok(false) => Some(WindowsAudioError::WinMm {
                        operation: "waveOutUnprepareHeader after reset",
                        code: WAVERR_STILLPLAYING,
                    }),
                    Err(error) => Some(error),
                };
                if first.is_none() {
                    first = error;
                }
            }
            // If close fails, leave still-prepared allocations in place; see
            // Slot::drop. Never pass a freed pointer to a failed driver.
            let close = result("waveOutClose", unsafe { waveOutClose(handle) });
            if close.is_err() {
                // A failed driver can still callback. Keep the instance and
                // event alive just as we keep any still-prepared slot alive.
                if let Some(completion) = self.completion.take() {
                    std::mem::forget(completion);
                }
            }
            if let Some(error) = first {
                Err(error)
            } else {
                close
            }
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            let _ = self.shutdown();
        }
    }

    pub(super) struct Worker {
        stop_requested: Arc<AtomicBool>,
        wake: Arc<WakeEvent>,
        done: mpsc::Receiver<Result<(), WindowsAudioError>>,
        handle: JoinHandle<()>,
    }

    impl Worker {
        pub(super) fn start(
            mut input: PcmConsumer,
            frames: usize,
        ) -> Result<Self, WindowsAudioError> {
            if !(64..=4096).contains(&frames) {
                return Err(WindowsAudioError::BufferFrames(frames));
            }
            if !input.producer_open() {
                return Err(WindowsAudioError::ProducerClosed);
            }
            let format = input.format();
            let samples = frames * usize::from(format.channels());
            let wake = Arc::new(WakeEvent::new()?);
            let device_wake = wake.clone();
            let (started_tx, started_rx) = mpsc::sync_channel(1);
            let (done_tx, done) = mpsc::sync_channel(1);
            let stop_requested = Arc::new(AtomicBool::new(false));
            let stopping = stop_requested.clone();
            let handle = thread::Builder::new()
                .name("wineglass-winmm".into())
                .spawn(move || {
                    let mut pcm = vec![0.0; samples];
                    let device = Device::open(format, samples, device_wake.clone()).and_then(
                        |mut device| {
                            if stopping.load(Ordering::Acquire) {
                                return Err(WindowsAudioError::StartupTimeout);
                            }
                            if !input.producer_open() {
                                return Err(WindowsAudioError::ProducerClosed);
                            }
                            device.pump(&mut input, &mut pcm)?;
                            // A producer could have disconnected between checks.
                            if device.pending == 0 {
                                return Err(WindowsAudioError::ProducerClosed);
                            }
                            Ok(device)
                        },
                    );
                    let final_result = match device {
                        Ok(mut device) => {
                            let delivered = started_tx.send(Ok(())).is_ok();
                            if delivered {
                                let pumped = loop {
                                    if stopping.load(Ordering::Acquire) {
                                        break Ok(());
                                    }
                                    if let Err(error) = device.pump(&mut input, &mut pcm) {
                                        break Err(error);
                                    }
                                    if !input.producer_open()
                                        && input.available_frames() == 0
                                        && device.pending == 0
                                    {
                                        break Ok(());
                                    }
                                    if let Err(error) = device_wake.wait(FALLBACK_WAIT_MS) {
                                        break Err(error);
                                    }
                                };
                                let shutdown = device.shutdown();
                                pumped.and(shutdown)
                            } else {
                                device.shutdown()
                            }
                        }
                        Err(error) => {
                            let _ = started_tx.send(Err(error.clone()));
                            Err(error)
                        }
                    };
                    let _ = done_tx.send(final_result);
                })
                .map_err(|error| WindowsAudioError::WorkerSpawn(error.to_string()))?;
            let worker = Self {
                stop_requested,
                wake,
                done,
                handle,
            };
            match started_rx.recv_timeout(DRIVER_DEADLINE) {
                Ok(Ok(())) => Ok(worker),
                Ok(Err(error)) => Err(error),
                Err(mpsc::RecvTimeoutError::Timeout) => Err(WindowsAudioError::StartupTimeout),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(WindowsAudioError::WorkerLost),
            }
        }

        fn request_stop(&self) {
            self.stop_requested.store(true, Ordering::Release);
            self.wake.signal();
        }

        pub(super) fn is_running(&self) -> bool {
            !self.handle.is_finished()
        }

        pub(super) fn stop(self) -> Result<(), WindowsAudioError> {
            self.request_stop();
            match self.done.recv_timeout(DRIVER_DEADLINE) {
                Ok(result) => result,
                Err(mpsc::RecvTimeoutError::Timeout) => Err(WindowsAudioError::ShutdownTimeout),
                Err(mpsc::RecvTimeoutError::Disconnected) => Err(WindowsAudioError::WorkerLost),
            }
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            self.request_stop();
            // Dropping the JoinHandle detaches. If a driver call blocks, it
            // retains its own buffers and cannot block the guest or desktop.
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn completion_callback_ignores_non_returns_and_drains_coalesced_slots() {
            let wake = Arc::new(WakeEvent::new().unwrap());
            let headers = [usize::MAX - 3, 0x2000, 0x3000];
            let state = Completion::new(headers, wake.clone());
            let instance = &state as *const Completion as usize;
            assert!(!wake.wait(0).unwrap(), "event starts nonsignaled");
            unsafe {
                output_callback(ptr::null_mut(), 0x03bb, instance, headers[0], 0);
                output_callback(ptr::null_mut(), WOM_DONE, instance, 0x4000, 0);
                output_callback(ptr::null_mut(), WOM_DONE, 0, headers[0], 0);
            }
            assert!(!wake.wait(0).unwrap());
            assert_eq!(state.take(), 0);
            unsafe {
                output_callback(ptr::null_mut(), WOM_DONE, instance, headers[2], 0);
                output_callback(ptr::null_mut(), WOM_DONE, instance, headers[0], 0);
            }
            assert!(wake.wait(0).unwrap());
            assert_eq!(state.take(), 0b101, "both returns survive one wake");
            assert!(!wake.wait(0).unwrap(), "wake auto-resets");
            wake.signal(); // Stop/spurious wake does not release a live header.
            assert!(wake.wait(0).unwrap());
            assert_eq!(state.take(), 0);
        }

        #[test]
        fn completion_servicing_sustains_the_same_three_short_buffers() {
            fn run(completion_driven: bool) -> (u64, usize) {
                use std::collections::VecDeque;
                // 40ms is an illustrative delayed polling opportunity, not a
                // measured WinMM timer value. Times are in 44.1kHz frame units.
                const FRAMES: u64 = 256;
                const HORIZON: u64 = 44_100;
                const POLL: u64 = HORIZON / 25;
                let wake = Arc::new(WakeEvent::new().unwrap());
                let headers = [0x1000, 0x2000, 0x3000];
                let state = Completion::new(headers, wake.clone());
                let instance = &state as *const Completion as usize;
                let mut queue: VecDeque<(u64, usize)> = (0..BUFFER_COUNT)
                    .map(|slot| (FRAMES * (slot as u64 + 1), slot))
                    .collect();
                let mut completed = 0;
                let mut max_in_flight = queue.len();
                for now in 1..=HORIZON {
                    if queue.front().is_some_and(|job| job.0 == now) {
                        let (_, slot) = queue.pop_front().unwrap();
                        completed += FRAMES;
                        unsafe {
                            output_callback(ptr::null_mut(), WOM_DONE, instance, headers[slot], 0);
                        }
                        // The model's old scheduler still observes the simulated
                        // notification, but does not service its completion until
                        // its pending polling opportunity.
                        assert!(wake.wait(0).unwrap());
                    }
                    if completion_driven || now % POLL == 0 {
                        let ready = state.take();
                        for slot in 0..BUFFER_COUNT {
                            if ready & (1 << slot) != 0 {
                                let last_end = queue.back().map_or(now, |job| job.0);
                                queue.push_back((last_end.max(now) + FRAMES, slot));
                            }
                        }
                    }
                    max_in_flight = max_in_flight.max(queue.len());
                }
                (completed, max_in_flight)
            }
            assert_eq!(run(false), (19_200, 3));
            assert_eq!(run(true), (44_032, 3));
        }

        #[test]
        fn winmm_layout_and_pcm_conversion_do_not_open_a_device() {
            assert_eq!(size_of::<WaveFormat>(), 18);
            assert_eq!(std::mem::offset_of!(WaveFormat, extra_size), 16);
            assert_eq!(
                size_of::<WaveHeader>(),
                if usize::BITS == 64 { 48 } else { 32 }
            );
            assert_eq!(std::mem::offset_of!(WaveHeader, data), 0);
            let f = format_for(PcmFormat::new(48_000, 2).unwrap());
            let (rate, align, average) = (
                f.samples_per_second,
                f.block_align,
                f.average_bytes_per_second,
            );
            assert_eq!((rate, align, average), (48_000, 4, 192_000));
            assert_eq!(
                [
                    pcm16(-2.0),
                    pcm16(-0.5),
                    pcm16(0.0),
                    pcm16(0.5),
                    pcm16(2.0),
                    pcm16(f32::NAN)
                ],
                [i16::MIN, -16_384, 0, 16_384, i16::MAX, 0]
            );
        }

        #[test]
        fn still_playing_keeps_both_allocations_pinned_until_fake_unprepare() {
            let mut slot = Slot::new(16);
            slot.prepared = true;
            let header = slot.header;
            assert_eq!(
                slot.release_when(|p| {
                    assert_eq!(header, p);
                    WAVERR_STILLPLAYING
                }),
                Ok(false)
            );
            assert!(slot.prepared);
            assert_eq!(slot.release_when(|_| 0), Ok(true));
            assert!(!slot.prepared);
        }
    }
}
