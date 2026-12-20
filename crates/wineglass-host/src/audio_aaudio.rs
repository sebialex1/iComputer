//! AAudio (Android) guest PCM output.
//!
//! The guest AudioToolbox bridge produces interleaved Float32 PCM into the
//! bounded ring in `audio_output`; this module pulls from the ring on AAudio's
//! real-time data callback. Only the open/close/start/stop lifecycle and the
//! callback copy live here — mixing, resampling and format conversion stay in
//! the bridge, exactly as on Windows.
//!
//! The crate targets API 26, so AAudio is linked directly: the linker then
//! verifies every symbol this module calls, which a runtime lookup could not do
//! on a machine with no attached device. Nothing here is verified on a device,
//! so this is compile-clean only unless a log says otherwise; failures surface AAudio's own result text.

use std::cell::UnsafeCell;
use std::ffi::{c_char, c_void, CStr};
use std::os::raw::c_int;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use crate::audio_output::sizing::{self, BufferTuner};
use crate::audio_output::PcmConsumer;

// AAudio public constants (aaudio/AAudio.h).
const DIRECTION_OUTPUT: i32 = 0;
const FORMAT_PCM_FLOAT: i32 = 2;
const SHARING_MODE_SHARED: i32 = 1;
const PERFORMANCE_MODE_NONE: i32 = 10;
const PERFORMANCE_MODE_LOW_LATENCY: i32 = 12;
const CALLBACK_RESULT_CONTINUE: i32 = 0;
const ERROR_DISCONNECTED: i32 = -899;
const CLOCK_MONOTONIC: i32 = 1;
/// Re-check the xrun counter every this many callbacks (it is a cheap atomic
/// read inside AAudio, but there is no reason to do it every burst).
const TUNE_EVERY_CALLBACKS: u32 = 4;
/// Give up restarting after this many consecutive failed reopen attempts.
const MAX_RESTART_ATTEMPTS: u32 = 5;

#[repr(C)]
struct AAudioStreamBuilder {
    _private: [u8; 0],
}

#[repr(C)]
struct AAudioStream {
    _private: [u8; 0],
}

type AaudioResult = i32;
type DataCallback =
    unsafe extern "C" fn(*mut AAudioStream, *mut c_void, *mut c_void, c_int) -> c_int;
type ErrorCallback = unsafe extern "C" fn(*mut AAudioStream, *mut c_void, AaudioResult);

#[link(name = "aaudio")]
extern "C" {
    fn AAudio_createStreamBuilder(builder: *mut *mut AAudioStreamBuilder) -> AaudioResult;
    fn AAudioStreamBuilder_setDirection(builder: *mut AAudioStreamBuilder, direction: i32);
    fn AAudioStreamBuilder_setSharingMode(builder: *mut AAudioStreamBuilder, mode: i32);
    fn AAudioStreamBuilder_setPerformanceMode(builder: *mut AAudioStreamBuilder, mode: i32);
    fn AAudioStreamBuilder_setFormat(builder: *mut AAudioStreamBuilder, format: i32);
    fn AAudioStreamBuilder_setChannelCount(builder: *mut AAudioStreamBuilder, channels: i32);
    fn AAudioStreamBuilder_setSampleRate(builder: *mut AAudioStreamBuilder, rate: i32);
    fn AAudioStreamBuilder_setBufferCapacityInFrames(
        builder: *mut AAudioStreamBuilder,
        frames: i32,
    );
    fn AAudioStreamBuilder_setDataCallback(
        builder: *mut AAudioStreamBuilder,
        callback: Option<DataCallback>,
        user_data: *mut c_void,
    );
    fn AAudioStreamBuilder_setErrorCallback(
        builder: *mut AAudioStreamBuilder,
        callback: Option<ErrorCallback>,
        user_data: *mut c_void,
    );
    fn AAudioStreamBuilder_openStream(
        builder: *mut AAudioStreamBuilder,
        stream: *mut *mut AAudioStream,
    ) -> AaudioResult;
    fn AAudioStreamBuilder_delete(builder: *mut AAudioStreamBuilder) -> AaudioResult;
    fn AAudioStream_requestStart(stream: *mut AAudioStream) -> AaudioResult;
    fn AAudioStream_requestStop(stream: *mut AAudioStream) -> AaudioResult;
    fn AAudioStream_close(stream: *mut AAudioStream) -> AaudioResult;
    fn AAudioStream_getFramesPerBurst(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getBufferCapacityInFrames(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getBufferSizeInFrames(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_setBufferSizeInFrames(stream: *mut AAudioStream, frames: i32) -> i32;
    fn AAudioStream_getXRunCount(stream: *mut AAudioStream) -> i32;
    fn AAudioStream_getFramesWritten(stream: *mut AAudioStream) -> i64;
    fn AAudioStream_getTimestamp(
        stream: *mut AAudioStream,
        clockid: i32,
        frame_position: *mut i64,
        time_nanoseconds: *mut i64,
    ) -> AaudioResult;
    fn AAudio_convertResultToText(code: AaudioResult) -> *const c_char;
}

fn result_text(code: AaudioResult) -> String {
    if code == 0 {
        return "OK".into();
    }
    let text = unsafe { AAudio_convertResultToText(code) };
    if text.is_null() {
        return format!("AAudio error {code}");
    }
    match unsafe { CStr::from_ptr(text) }.to_str() {
        Ok(value) => format!("{value} ({code})"),
        Err(_) => format!("AAudio error {code}"),
    }
}

fn check(code: AaudioResult, what: &str) -> Result<(), String> {
    if code == 0 {
        Ok(())
    } else {
        Err(format!("{what} failed: {}", result_text(code)))
    }
}

fn monotonic_ns() -> i64 {
    let mut ts = libc_timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec
        .saturating_mul(1_000_000_000)
        .saturating_add(ts.tv_nsec)
}

#[repr(C)]
struct libc_timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

extern "C" {
    fn clock_gettime(clock: i32, ts: *mut libc_timespec) -> c_int;
}

/// State shared between the owner, AAudio's callbacks and the restart thread.
struct Inner {
    /// Current stream; guarded so close/restart/queries never race.
    stream: Mutex<*mut AAudioStream>,
    /// Touched only by the data callback of the single live stream. A restart
    /// closes the old stream (which waits out its callback) before opening the
    /// next, so there is never more than one reader.
    consumer: UnsafeCell<crate::audio_output::PcmConsumer>,
    tuner: UnsafeCell<BufferTuner>,
    callbacks: UnsafeCell<u32>,
    sample_rate: i32,
    channels: usize,
    capacity: i32,
    running: AtomicBool,
    closed: AtomicBool,
    restarting: AtomicBool,
    restarts: AtomicI32,
}

unsafe impl Send for Inner {}
unsafe impl Sync for Inner {}

unsafe extern "C" fn data_callback(
    stream: *mut AAudioStream,
    user_data: *mut c_void,
    audio_data: *mut c_void,
    num_frames: c_int,
) -> c_int {
    // Real-time context: no allocation, locking or logging here.
    if user_data.is_null() || audio_data.is_null() || num_frames <= 0 {
        return CALLBACK_RESULT_CONTINUE;
    }
    let inner = &*(user_data as *const Inner);
    let samples = (num_frames as usize).saturating_mul(inner.channels);
    let out = std::slice::from_raw_parts_mut(audio_data as *mut f32, samples);
    // `read_into` zero-fills whatever the ring cannot supply, so an underrun is
    // silence rather than stale device memory.
    let _ = (*inner.consumer.get()).read_into(out);

    let count = &mut *inner.callbacks.get();
    *count = count.wrapping_add(1);
    if *count % TUNE_EVERY_CALLBACKS == 0 {
        if let Some(size) = (*inner.tuner.get()).observe(AAudioStream_getXRunCount(stream)) {
            AAudioStream_setBufferSizeInFrames(stream, size);
        }
    }
    CALLBACK_RESULT_CONTINUE
}

unsafe extern "C" fn error_callback(
    _stream: *mut AAudioStream,
    user_data: *mut c_void,
    error: AaudioResult,
) {
    if user_data.is_null() {
        return;
    }
    // Callbacks must not close their own stream, so hand off to a thread.
    let raw = user_data as *const Inner;
    Arc::increment_strong_count(raw);
    let inner = Arc::from_raw(raw);
    if error != ERROR_DISCONNECTED || inner.closed.load(Ordering::Acquire) {
        inner.running.store(false, Ordering::Release);
        return;
    }
    if inner.restarting.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("aaudio-restart".into())
        .spawn(move || restart(inner));
    if spawned.is_err() {
        // The closure (and its Arc) is dropped; mark the sink dead.
        let inner = &*raw;
        inner.running.store(false, Ordering::Release);
        inner.restarting.store(false, Ordering::Release);
    }
}

/// Reopens the stream on the default device after a disconnect (headphones,
/// route change). The ring and consumer are reused, so guest audio continues.
fn restart(inner: Arc<Inner>) {
    for attempt in 0..MAX_RESTART_ATTEMPTS {
        if inner.closed.load(Ordering::Acquire) {
            break;
        }
        let mut guard = inner.stream.lock().unwrap_or_else(|e| e.into_inner());
        if inner.closed.load(Ordering::Acquire) {
            break;
        }
        let old = std::mem::replace(&mut *guard, null_mut());
        if !old.is_null() {
            unsafe {
                let _ = AAudioStream_requestStop(old);
                let _ = AAudioStream_close(old);
            }
        }
        match unsafe { open_stream(&inner) } {
            Ok(stream) => {
                *guard = stream;
                inner.restarts.fetch_add(1, Ordering::AcqRel);
                inner.running.store(true, Ordering::Release);
                inner.restarting.store(false, Ordering::Release);
                eprintln!(
                    "[AAudio] stream restarted after disconnect (attempt {})",
                    attempt + 1
                );
                return;
            }
            Err(error) => {
                eprintln!("[AAudio] restart attempt {} failed: {error}", attempt + 1);
            }
        }
        drop(guard);
        std::thread::sleep(std::time::Duration::from_millis(
            200 * (u64::from(attempt) + 1),
        ));
    }
    inner.running.store(false, Ordering::Release);
    inner.restarting.store(false, Ordering::Release);
}

/// Builds, opens and starts a stream wired to `inner`. LOW_LATENCY first
/// (MMAP fast path where the device has one); if the device refuses, retry
/// with the default performance mode rather than failing audio entirely.
unsafe fn open_stream(inner: &Arc<Inner>) -> Result<*mut AAudioStream, String> {
    let user_data = Arc::as_ptr(inner) as *mut c_void;
    let mut last = String::new();
    for mode in [PERFORMANCE_MODE_LOW_LATENCY, PERFORMANCE_MODE_NONE] {
        let mut builder: *mut AAudioStreamBuilder = null_mut();
        check(
            AAudio_createStreamBuilder(&mut builder),
            "AAudio_createStreamBuilder",
        )?;
        if builder.is_null() {
            return Err("AAudio_createStreamBuilder returned null".into());
        }
        AAudioStreamBuilder_setDirection(builder, DIRECTION_OUTPUT);
        AAudioStreamBuilder_setSharingMode(builder, SHARING_MODE_SHARED);
        AAudioStreamBuilder_setPerformanceMode(builder, mode);
        AAudioStreamBuilder_setFormat(builder, FORMAT_PCM_FLOAT);
        AAudioStreamBuilder_setChannelCount(builder, inner.channels as i32);
        AAudioStreamBuilder_setSampleRate(builder, inner.sample_rate);
        AAudioStreamBuilder_setBufferCapacityInFrames(builder, inner.capacity);
        // Callback size is left unspecified so it follows the device burst.
        AAudioStreamBuilder_setDataCallback(builder, Some(data_callback), user_data);
        AAudioStreamBuilder_setErrorCallback(builder, Some(error_callback), user_data);

        let mut stream: *mut AAudioStream = null_mut();
        let opened = AAudioStreamBuilder_openStream(builder, &mut stream);
        let _ = AAudioStreamBuilder_delete(builder);
        if let Err(error) = check(opened, "AAudioStreamBuilder_openStream") {
            last = error;
            continue;
        }
        if stream.is_null() {
            last = "AAudioStreamBuilder_openStream returned null".into();
            continue;
        }
        let burst = AAudioStream_getFramesPerBurst(stream);
        let capacity = AAudioStream_getBufferCapacityInFrames(stream).max(1);
        let initial = sizing::initial_buffer_frames(burst, capacity);
        AAudioStream_setBufferSizeInFrames(stream, initial);
        *inner.tuner.get() = BufferTuner::new(
            AAudioStream_getBufferSizeInFrames(stream).max(1),
            capacity,
            burst,
        );
        if let Err(error) = check(
            AAudioStream_requestStart(stream),
            "AAudioStream_requestStart",
        ) {
            let _ = AAudioStream_close(stream);
            last = error;
            continue;
        }
        eprintln!(
            "[AAudio] open mode={} burst={burst} buffer={} capacity={capacity}",
            if mode == PERFORMANCE_MODE_LOW_LATENCY {
                "low_latency"
            } else {
                "none"
            },
            AAudioStream_getBufferSizeInFrames(stream),
        );
        return Ok(stream);
    }
    Err(last)
}

/// An open AAudio output stream fed by the guest PCM ring.
pub struct AaudioOutput {
    inner: Arc<Inner>,
}

impl AaudioOutput {
    /// Opens a shared-mode Float32 output at the guest ring's rate/channels.
    ///
    /// `buffer_frames` is the maximum device-side cushion. The stream starts
    /// at two device bursts and grows one burst per observed underrun up to
    /// this value, so quiet devices stay low-latency and busy ones stop glitching.
    pub fn start(consumer: PcmConsumer, buffer_frames: usize) -> Result<Self, String> {
        let format = consumer.format();
        let inner = Arc::new(Inner {
            stream: Mutex::new(null_mut()),
            consumer: UnsafeCell::new(consumer),
            tuner: UnsafeCell::new(BufferTuner::new(1, 1, 0)),
            callbacks: UnsafeCell::new(0),
            sample_rate: format.sample_rate() as i32,
            channels: usize::from(format.channels()),
            capacity: sizing::capacity_frames(buffer_frames),
            running: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            restarting: AtomicBool::new(false),
            restarts: AtomicI32::new(0),
        });
        let stream = unsafe { open_stream(&inner)? };
        *inner.stream.lock().unwrap_or_else(|e| e.into_inner()) = stream;
        inner.running.store(true, Ordering::Release);
        Ok(Self { inner })
    }

    /// False after an unrecoverable error or once stopped. A disconnect that
    /// is being restarted still reports true-after-recovery, false meanwhile.
    pub fn is_running(&self) -> bool {
        self.inner.running.load(Ordering::Acquire)
    }

    /// Number of successful stream restarts after device disconnects.
    pub fn restart_count(&self) -> i32 {
        self.inner.restarts.load(Ordering::Acquire)
    }

    /// Cumulative underruns reported by AAudio for the current stream.
    pub fn xrun_count(&self) -> Option<i32> {
        let guard = self.inner.stream.lock().ok()?;
        if guard.is_null() {
            return None;
        }
        Some(unsafe { AAudioStream_getXRunCount(*guard) })
    }

    /// Current device buffer size in frames.
    pub fn buffer_size_frames(&self) -> Option<i32> {
        let guard = self.inner.stream.lock().ok()?;
        if guard.is_null() {
            return None;
        }
        Some(unsafe { AAudioStream_getBufferSizeInFrames(*guard) })
    }

    /// Estimated app-to-speaker latency in milliseconds from the stream's
    /// presentation timestamp; None until the device has produced one.
    pub fn latency_ms(&self) -> Option<f64> {
        let guard = self.inner.stream.lock().ok()?;
        if guard.is_null() {
            return None;
        }
        let stream = *guard;
        let (mut position, mut time) = (0i64, 0i64);
        let code =
            unsafe { AAudioStream_getTimestamp(stream, CLOCK_MONOTONIC, &mut position, &mut time) };
        if code != 0 {
            return None;
        }
        let written = unsafe { AAudioStream_getFramesWritten(stream) };
        let rate = i64::from(self.inner.sample_rate);
        let frames = sizing::output_latency_frames(written, position, time, monotonic_ns(), rate);
        Some(frames as f64 * 1000.0 / rate as f64)
    }

    /// Stops and closes the stream. Safe to call twice; `Drop` closes the rest.
    pub fn stop(self) -> Result<(), String> {
        match self.close_stream() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn close_stream(&self) -> Option<String> {
        self.inner.closed.store(true, Ordering::Release);
        self.inner.running.store(false, Ordering::Release);
        let mut guard = self.inner.stream.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_null() {
            return None;
        }
        let stream = std::mem::replace(&mut *guard, null_mut());
        unsafe {
            let _ = AAudioStream_requestStop(stream);
            // AAudio's close waits for any in-flight data callback; `inner`
            // outlives it because this struct still holds the Arc.
            let code = AAudioStream_close(stream);
            if code == 0 {
                None
            } else {
                Some(format!("AAudioStream_close failed: {}", result_text(code)))
            }
        }
    }
}

impl Drop for AaudioOutput {
    fn drop(&mut self) {
        let _ = self.close_stream();
    }
}
