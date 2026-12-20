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
//! so this is compile-clean only; failures surface AAudio's own result text.

use std::ffi::{c_char, c_void, CStr};
use std::os::raw::c_int;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::audio_output::PcmConsumer;

// AAudio public constants (aaudio/AAudio.h).
const DIRECTION_OUTPUT: i32 = 0;
const FORMAT_PCM_FLOAT: i32 = 2;
const SHARING_MODE_SHARED: i32 = 1;
const CALLBACK_RESULT_CONTINUE: i32 = 0;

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

#[link(name = "aaudio")]
extern "C" {
    fn AAudio_createStreamBuilder(builder: *mut *mut AAudioStreamBuilder) -> AaudioResult;
    fn AAudioStreamBuilder_setDirection(builder: *mut AAudioStreamBuilder, direction: i32);
    fn AAudioStreamBuilder_setSharingMode(builder: *mut AAudioStreamBuilder, mode: i32);
    fn AAudioStreamBuilder_setFormat(builder: *mut AAudioStreamBuilder, format: i32);
    fn AAudioStreamBuilder_setChannelCount(builder: *mut AAudioStreamBuilder, channels: i32);
    fn AAudioStreamBuilder_setSampleRate(builder: *mut AAudioStreamBuilder, rate: i32);
    fn AAudioStreamBuilder_setBufferCapacityInFrames(
        builder: *mut AAudioStreamBuilder,
        frames: i32,
    );
    fn AAudioStreamBuilder_setFramesPerDataCallback(builder: *mut AAudioStreamBuilder, frames: i32);
    fn AAudioStreamBuilder_setDataCallback(
        builder: *mut AAudioStreamBuilder,
        callback: Option<DataCallback>,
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

/// State the real-time callback touches. The consumer is only read here, from
/// AAudio's callback thread, and only while the stream is open.
struct CallbackState {
    consumer: PcmConsumer,
}

unsafe extern "C" fn data_callback(
    _stream: *mut AAudioStream,
    user_data: *mut c_void,
    audio_data: *mut c_void,
    num_frames: c_int,
) -> c_int {
    // Real-time context: no allocation, locking or logging here.
    if user_data.is_null() || audio_data.is_null() || num_frames <= 0 {
        return CALLBACK_RESULT_CONTINUE;
    }
    let state = &mut *(user_data as *mut CallbackState);
    let channels = usize::from(state.consumer.format().channels());
    let frames = num_frames as usize;
    let samples = frames.saturating_mul(channels);
    let out = std::slice::from_raw_parts_mut(audio_data as *mut f32, samples);
    // `read_into` zero-fills whatever the ring cannot supply, so an underrun is
    // silence rather than stale device memory.
    let _ = state.consumer.read_into(out);
    CALLBACK_RESULT_CONTINUE
}

/// An open AAudio output stream fed by the guest PCM ring.
pub struct AaudioOutput {
    stream: *mut AAudioStream,
    /// Kept alive for the lifetime of the stream; the callback holds its address.
    _state: Box<CallbackState>,
    running: AtomicBool,
}

// The stream pointer is only used from the thread that owns this value, and the
// callback state is only accessed by AAudio's callback thread while open.
unsafe impl Send for AaudioOutput {}

impl AaudioOutput {
    /// Opens a shared-mode Float32 output at the guest ring's rate/channels.
    ///
    /// `buffer_frames` is the device-side cushion AAudio keeps filled. Left to
    /// its default the stream asks for very small bursts, so a guest pumped once
    /// per display tick cannot keep up and the output stutters.
    pub fn start(consumer: PcmConsumer, buffer_frames: usize) -> Result<Self, String> {
        let format = consumer.format();
        let mut state = Box::new(CallbackState { consumer });
        let user_data = (&mut *state) as *mut CallbackState as *mut c_void;

        unsafe {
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
            AAudioStreamBuilder_setFormat(builder, FORMAT_PCM_FLOAT);
            AAudioStreamBuilder_setChannelCount(builder, i32::from(format.channels()));
            AAudioStreamBuilder_setSampleRate(builder, format.sample_rate() as i32);
            let buffer_frames = buffer_frames.clamp(64, 8192) as i32;
            AAudioStreamBuilder_setBufferCapacityInFrames(builder, buffer_frames);
            AAudioStreamBuilder_setFramesPerDataCallback(builder, buffer_frames / 2);
            AAudioStreamBuilder_setDataCallback(builder, Some(data_callback), user_data);

            let mut stream: *mut AAudioStream = null_mut();
            let opened = AAudioStreamBuilder_openStream(builder, &mut stream);
            let _ = AAudioStreamBuilder_delete(builder);
            check(opened, "AAudioStreamBuilder_openStream")?;
            if stream.is_null() {
                return Err("AAudioStreamBuilder_openStream returned null".into());
            }
            if let Err(error) = check(
                AAudioStream_requestStart(stream),
                "AAudioStream_requestStart",
            ) {
                let _ = AAudioStream_close(stream);
                return Err(error);
            }
            Ok(Self {
                stream,
                _state: state,
                running: AtomicBool::new(true),
            })
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Stops and closes the stream. Safe to call twice; `Drop` closes the rest.
    pub fn stop(mut self) -> Result<(), String> {
        match self.close_stream() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn close_stream(&mut self) -> Option<String> {
        if self.stream.is_null() {
            return None;
        }
        let stream = std::mem::replace(&mut self.stream, null_mut());
        self.running.store(false, Ordering::Release);
        unsafe {
            let _ = AAudioStream_requestStop(stream);
            // AAudio's close waits for any in-flight data callback, so the
            // callback state must outlive this call and is dropped afterwards.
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
