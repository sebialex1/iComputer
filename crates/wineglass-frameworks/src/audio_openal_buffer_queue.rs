//! OpenAL buffer queue: streaming playback semantics with measured behaviour.
//!
//! The model follows the OpenAL 1.1 specification for the buffer-queue part of
//! the API, which is what a game uses to stream decoded audio:
//!
//! * A source starts in `AL_INITIAL` (0x1011). `alSourceQueueBuffers` is "legal on
//!   a source in any playback state (to allow for streaming, queuing has to be
//!   possible on an AL_PLAYING source)", and the first queued buffer moves the
//!   source's type to `AL_STREAMING` (0x1029).
//! * `AL_BUFFERS_QUEUED` (0x1015) counts everything in the queue, "including
//!   those not yet played, the one currently playing, and the ones that have been
//!   played already". `AL_BUFFERS_PROCESSED` (0x1016) counts the entries that
//!   have finished playing; "on a source in the AL_STOPPED state, all buffers are
//!   processed. On a source in the AL_INITIAL state, no buffers are processed".
//! * `alSourceUnqueueBuffers` "removes a number of buffers entries that have
//!   finished processing, in the order of appearance, from the queue", and
//!   removing more than that is an error. Removal of a pending or current entry is
//!   only possible once the source is stopped, when the whole queue counts as
//!   processed.
//! * "A playing source will enter the AL_STOPPED state if it completes playback
//!   of the last buffer in its queue."
//! * `alSourcePlay` on an already playing source "will restart at the beginning"
//!   (OpenAL Programmer's Guide).
//! * A looping source "will never fully process buffers because they will be set
//!   to play again for when the source loops" (openal-soft documentation of
//!   `AL_BUFFERS_PROCESSED`).
//!
//! Consumed time is computed exactly, not by sampling a wall clock: the caller
//! feeds elapsed nanoseconds and the model converts them to sample frames with
//! integer `u128` arithmetic, carrying the sub-frame remainder between calls. A
//! 1 s buffer at 1000 Hz therefore takes exactly 1 s of advances to process, no
//! matter how the advances are split. That makes the latency and underrun numbers
//! in the tests reproducible instead of approximate.
//!
//! Measured behaviour this module reports per source: the number of underruns (a
//! playing source that ran dry and went `AL_STOPPED`), the queue depth in buffers,
//! and the queued audio in milliseconds. Those are the numbers the task asks for
//! and they are computed from the queue itself.
//!
//! Not implemented here, and logged rather than faked:
//!
//! * Actual audio output. There is no mixer sink wired for OpenAL, so sample data
//!   is stored and measured but never handed to the platform audio device; the
//!   glue logs `output gated reason=no-openal-mixer-sink` once per source play.
//! * Gain, pitch, attenuation and 3D positioning. They do not affect queue
//!   accounting, and reporting a gain the mixer never applies would be a fake
//!   control, so `AL_GAIN`/`AL_PITCH`/position parameters are reported as
//!   unmodelled with a ranked missing-API line.
//! * Static (non-queued) playback through `alSourcei(source, AL_BUFFER, ...)`.
//!   This task is the queue; the static path is left to the generic import log
//!   instead of being half-implemented here.

#![allow(dead_code)]
#![allow(unexpected_cfgs)] // `wg_standalone_core` is a rustc --cfg, not a Cargo feature

/// `AL_NO_ERROR`.
pub const AL_NO_ERROR: i32 = 0;
/// `AL_INVALID_NAME`: "a non-positive or invalid name".
pub const AL_INVALID_NAME: i32 = 0xA001;
/// `AL_INVALID_ENUM`: "an invalid enumeration value".
pub const AL_INVALID_ENUM: i32 = 0xA002;
/// `AL_INVALID_VALUE`: "an invalid value for an argument".
pub const AL_INVALID_VALUE: i32 = 0xA003;
/// `AL_INVALID_OPERATION`: "an invalid operation for the current context".
pub const AL_INVALID_OPERATION: i32 = 0xA004;

/// `AL_SOURCE_STATE`.
pub const AL_SOURCE_STATE: i32 = 0x1010;
pub const AL_INITIAL: i32 = 0x1011;
pub const AL_PLAYING: i32 = 0x1012;
pub const AL_PAUSED: i32 = 0x1013;
pub const AL_STOPPED: i32 = 0x1014;
/// `AL_BUFFERS_QUEUED`.
pub const AL_BUFFERS_QUEUED: i32 = 0x1015;
/// `AL_BUFFERS_PROCESSED`.
pub const AL_BUFFERS_PROCESSED: i32 = 0x1016;
/// `AL_SOURCE_TYPE`.
pub const AL_SOURCE_TYPE: i32 = 0x1027;
pub const AL_STATIC: i32 = 0x1028;
pub const AL_STREAMING: i32 = 0x1029;
pub const AL_UNDETERMINED: i32 = 0x1030;
/// `AL_LOOPING`.
pub const AL_LOOPING: i32 = 0x1007;

/// `AL_FORMAT_MONO8`.
pub const AL_FORMAT_MONO8: i32 = 0x1100;
/// `AL_FORMAT_MONO16`.
pub const AL_FORMAT_MONO16: i32 = 0x1101;
/// `AL_FORMAT_STEREO8`.
pub const AL_FORMAT_STEREO8: i32 = 0x1102;
/// `AL_FORMAT_STEREO16`.
pub const AL_FORMAT_STEREO16: i32 = 0x1103;

/// Buffer query parameters.
pub const AL_FREQUENCY: i32 = 0x2001;
pub const AL_BITS: i32 = 0x2002;
pub const AL_CHANNELS: i32 = 0x2003;
pub const AL_SIZE: i32 = 0x2004;

/// Nanoseconds in one second, as the fixed-point unit of time here.
const NANOS_PER_SECOND: u128 = 1_000_000_000;

/// Largest single buffer this model stores, in bytes.
pub const MAX_BUFFER_BYTES: usize = 32 * 1024 * 1024;
/// Largest total sample data retained across all buffers, so a guest cannot make
/// the model hold arbitrary amounts of memory.
pub const MAX_RETAINED_BYTES: usize = 64 * 1024 * 1024;
/// Largest number of buffers, so a guest loop cannot grow the model without bound.
pub const MAX_BUFFERS: usize = 4096;
/// Largest number of sources.
pub const MAX_SOURCES: usize = 1024;
/// Largest single queue of buffers on one source.
pub const MAX_QUEUE: usize = 1024;

/// Samples per frame and bits per sample for a format, or `None` when the format
/// is not one this model supports.
pub fn format_shape(format: i32) -> Option<(u32, u32)> {
    // (bits per sample, channels)
    Some(match format {
        AL_FORMAT_MONO8 => (8, 1),
        AL_FORMAT_MONO16 => (16, 1),
        AL_FORMAT_STEREO8 => (8, 2),
        AL_FORMAT_STEREO16 => (16, 2),
        _ => return None,
    })
}

/// Bytes in one sample frame (all channels, one sample each).
pub fn frame_size(format: i32) -> Option<u32> {
    let (bits, channels) = format_shape(format)?;
    Some(bits / 8 * channels)
}

/// Frames in a buffer of `bytes` bytes.
///
/// A trailing partial frame is not a frame, so it is dropped: the count is the
/// floor of `bytes / frame_size`.
pub fn frames_for(format: i32, bytes: u32) -> Option<u64> {
    let size = frame_size(format)?;
    Some(u64::from(bytes) / u64::from(size))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Buffer {
    pub format: i32,
    pub freq: i32,
    pub bytes: u32,
    pub frames: u64,
    /// The sample data `alBufferData` copied, kept so a future mixer sink has
    /// something to play and so `AL_SIZE` reports what was really stored.
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    /// Buffer names still in the queue, oldest first: pending, then current, then
    /// processed.
    pub queue: Vec<u32>,
    /// Entries at the front of `queue` that have finished playing.
    pub processed: usize,
    /// Frames already played of the current (first unprocessed) entry.
    pub consumed_frames: u64,
    /// Sub-frame time carried between `advance` calls, in nanoseconds.
    pub carry_nanos: u128,
    pub state: i32,
    pub looping: bool,
    /// Times this source was playing and ran out of queued audio.
    pub underruns: u64,
    /// Whether it ever had a queued buffer, which is what makes it `AL_STREAMING`.
    pub streamed: bool,
}

impl Source {
    fn new() -> Self {
        Self {
            queue: Vec::new(),
            processed: 0,
            consumed_frames: 0,
            carry_nanos: 0,
            state: AL_INITIAL,
            looping: false,
            underruns: 0,
            streamed: false,
        }
    }

    /// `AL_BUFFERS_QUEUED`: everything in the queue.
    pub fn buffers_queued(&self) -> usize {
        self.queue.len()
    }

    /// `AL_BUFFERS_PROCESSED`: per the specification, all of a stopped source's
    /// buffers are processed and none of an initial source's are.
    pub fn buffers_processed(&self) -> usize {
        match self.state {
            AL_STOPPED => self.queue.len(),
            AL_INITIAL => 0,
            _ => self.processed.min(self.queue.len()),
        }
    }

    /// `AL_SOURCE_TYPE`: streaming once a buffer has been queued.
    pub fn source_type(&self) -> i32 {
        if self.streamed {
            AL_STREAMING
        } else {
            AL_UNDETERMINED
        }
    }
}

/// The OpenAL state this model keeps: buffers, sources, and the error flag.
#[derive(Debug, Clone, Default)]
pub struct AlState {
    buffers: Vec<(u32, Buffer)>,
    sources: Vec<(u32, Source)>,
    next_name: u32,
    retained: usize,
    /// Last monotonic clock reading handed to `advance_to`, in nanoseconds.
    clock: u64,
    error: i32,
    unsupported: MissingTally,
    /// Set once the gating log line has been emitted.
    gate_logged: bool,
}

impl AlState {
    pub fn new() -> Self {
        Self {
            next_name: 1,
            ..Self::default()
        }
    }

    fn set_error(&mut self, error: i32) {
        self.error = error;
    }

    /// Record an error the way the C entry points do when they reject a call.
    pub fn raise(&mut self, error: i32) {
        self.set_error(error);
    }

    /// `alGetError`: returns the last error and clears it.
    pub fn get_error(&mut self) -> i32 {
        std::mem::replace(&mut self.error, AL_NO_ERROR)
    }

    pub fn error(&self) -> i32 {
        self.error
    }

    pub fn buffer(&self, name: u32) -> Option<&Buffer> {
        self.buffers
            .iter()
            .find(|(id, _)| *id == name)
            .map(|(_, buffer)| buffer)
    }

    pub fn source(&self, name: u32) -> Option<&Source> {
        self.sources
            .iter()
            .find(|(id, _)| *id == name)
            .map(|(_, source)| source)
    }

    fn source_mut(&mut self, name: u32) -> Option<&mut Source> {
        self.sources
            .iter_mut()
            .find(|(id, _)| *id == name)
            .map(|(_, source)| source)
    }

    /// `alGenBuffers`. Returns the new names, or an empty vector when the cap is
    /// reached (the caller reports `AL_OUT_OF_MEMORY` semantics by leaving the
    /// array untouched).
    pub fn gen_buffers(&mut self, count: usize) -> Vec<u32> {
        if count == 0 {
            return Vec::new();
        }
        if self.buffers.len() + count > MAX_BUFFERS {
            self.set_error(AL_INVALID_VALUE);
            return Vec::new();
        }
        let mut names = Vec::with_capacity(count);
        for _ in 0..count {
            let name = self.next_name;
            self.next_name += 1;
            self.buffers.push((
                name,
                Buffer {
                    format: 0,
                    freq: 0,
                    bytes: 0,
                    frames: 0,
                    data: Vec::new(),
                },
            ));
            names.push(name);
        }
        names
    }

    /// `alDeleteBuffers`. A name that is still queued on a source cannot be
    /// deleted: the specification marks it illegal to change a pending entry.
    pub fn delete_buffers(&mut self, names: &[u32]) -> i32 {
        for name in names {
            if self.buffer(*name).is_none() {
                self.set_error(AL_INVALID_NAME);
                return AL_INVALID_NAME;
            }
        }
        for name in names {
            let queued = self
                .sources
                .iter()
                .any(|(_, source)| source.queue.contains(name));
            if queued {
                self.set_error(AL_INVALID_OPERATION);
                return AL_INVALID_OPERATION;
            }
        }
        let released: usize = self
            .buffers
            .iter()
            .filter(|(id, _)| names.contains(id))
            .map(|(_, buffer)| buffer.data.len())
            .sum();
        self.retained -= released;
        self.buffers.retain(|(id, _)| !names.contains(id));
        AL_NO_ERROR
    }

    /// `alBufferData`. Format must be known, the frequency positive, and the data
    /// within the caps; data is copied. Nothing is stored on error, so a failed
    /// call leaves the buffer exactly as it was.
    pub fn buffer_data(&mut self, name: u32, format: i32, data: &[u8], freq: i32) -> i32 {
        let Some(existing) = self.buffer(name) else {
            self.set_error(AL_INVALID_NAME);
            return AL_INVALID_NAME;
        };
        let previous = existing.data.len();
        let bytes = data.len() as u32;
        let Some(frames) = frames_for(format, bytes) else {
            self.set_error(AL_INVALID_ENUM);
            return AL_INVALID_ENUM;
        };
        if freq <= 0 || data.len() > MAX_BUFFER_BYTES {
            self.set_error(AL_INVALID_VALUE);
            return AL_INVALID_VALUE;
        }
        let retained_after = self.retained - previous + data.len();
        if retained_after > MAX_RETAINED_BYTES {
            self.set_error(AL_INVALID_VALUE);
            return AL_INVALID_VALUE;
        }
        self.retained = retained_after;
        if let Some((_, buffer)) = self.buffers.iter_mut().find(|(id, _)| *id == name) {
            *buffer = Buffer {
                format,
                freq,
                bytes,
                frames,
                data: data.to_vec(),
            };
        }
        AL_NO_ERROR
    }

    /// Total sample bytes retained across all buffers.
    pub fn retained_bytes(&self) -> usize {
        self.retained
    }

    /// `alGetBufferi`-style query.
    pub fn buffer_param(&mut self, name: u32, param: i32) -> Option<i32> {
        let Some(buffer) = self.buffer(name).cloned() else {
            self.set_error(AL_INVALID_NAME);
            return None;
        };
        let (bits, channels) = format_shape(buffer.format).unwrap_or((0, 0));
        match param {
            AL_FREQUENCY => Some(buffer.freq),
            AL_BITS => Some(bits as i32),
            AL_CHANNELS => Some(channels as i32),
            AL_SIZE => Some(buffer.bytes as i32),
            _ => {
                self.set_error(AL_INVALID_ENUM);
                None
            }
        }
    }

    /// `alGenSources`.
    pub fn gen_sources(&mut self, count: usize) -> Vec<u32> {
        if count == 0 {
            return Vec::new();
        }
        if self.sources.len() + count > MAX_SOURCES {
            self.set_error(AL_INVALID_VALUE);
            return Vec::new();
        }
        let mut names = Vec::with_capacity(count);
        for _ in 0..count {
            let name = self.next_name;
            self.next_name += 1;
            self.sources.push((name, Source::new()));
            names.push(name);
        }
        names
    }

    /// `alDeleteSources`.
    pub fn delete_sources(&mut self, names: &[u32]) -> i32 {
        for name in names {
            if self.source(*name).is_none() {
                self.set_error(AL_INVALID_NAME);
                return AL_INVALID_NAME;
            }
        }
        self.sources.retain(|(id, _)| !names.contains(id));
        AL_NO_ERROR
    }

    /// `alSourceQueueBuffers`. Legal in any playback state; a queued buffer that
    /// does not exist, or a full queue, is an error and nothing is queued.
    pub fn queue_buffers(&mut self, source: u32, names: &[u32]) -> i32 {
        let Some(existing) = self.source(source) else {
            self.set_error(AL_INVALID_NAME);
            return AL_INVALID_NAME;
        };
        let queued: Vec<u32> = existing.queue.clone();
        let queued_len = queued.len();
        for name in names {
            if self.buffer(*name).is_none() {
                self.set_error(AL_INVALID_NAME);
                return AL_INVALID_NAME;
            }
            if queued.contains(name) {
                // The same buffer twice in one queue would make its deletion
                // ambiguous; OpenAL forbids changing a pending entry.
                self.set_error(AL_INVALID_OPERATION);
                return AL_INVALID_OPERATION;
            }
        }
        if queued_len + names.len() > MAX_QUEUE {
            self.set_error(AL_INVALID_VALUE);
            return AL_INVALID_VALUE;
        }
        if let Some(target) = self.source_mut(source) {
            target.queue.extend_from_slice(names);
            if !names.is_empty() {
                target.streamed = true;
            }
        }
        AL_NO_ERROR
    }

    /// `alSourceUnqueueBuffers`. Only processed entries can be removed, in queue
    /// order; asking for more than that is `AL_INVALID_VALUE` and removes nothing.
    pub fn unqueue_buffers(&mut self, source: u32, count: usize) -> Result<Vec<u32>, i32> {
        let Some(existing) = self.source(source) else {
            self.set_error(AL_INVALID_NAME);
            return Err(AL_INVALID_NAME);
        };
        let processed = existing.buffers_processed();
        if count > processed {
            self.set_error(AL_INVALID_VALUE);
            return Err(AL_INVALID_VALUE);
        }
        let removed: Vec<u32> = existing.queue.iter().take(count).copied().collect();
        if let Some(target) = self.source_mut(source) {
            target.queue.drain(..count);
            target.processed = target.processed.saturating_sub(count);
            // A stopped source keeps its "everything is processed" answer, which
            // now covers exactly the entries that are left.
            if target.state == AL_STOPPED && target.queue.is_empty() {
                target.processed = 0;
            }
            if target.queue.is_empty() {
                target.streamed = false;
                target.consumed_frames = 0;
                target.carry_nanos = 0;
                target.state = AL_INITIAL;
            }
        }
        Ok(removed)
    }

    /// `alSourcePlay`. Playing an already playing source restarts it at the
    /// beginning, per the Programmer's Guide; playing with nothing queued is a
    /// source that has already underrun.
    pub fn play(&mut self, source: u32) -> i32 {
        let Some(existing) = self.source(source) else {
            self.set_error(AL_INVALID_NAME);
            return AL_INVALID_NAME;
        };
        let empty = existing.queue.is_empty();
        let already_playing = existing.state == AL_PLAYING;
        if let Some(target) = self.source_mut(source) {
            if empty {
                target.state = AL_STOPPED;
                target.underruns += 1;
            } else if already_playing {
                target.processed = 0;
                target.consumed_frames = 0;
                target.carry_nanos = 0;
                target.state = AL_PLAYING;
            } else {
                target.state = AL_PLAYING;
            }
        }
        AL_NO_ERROR
    }

    /// `alSourceStop`: everything in the queue counts as processed afterwards.
    pub fn stop(&mut self, source: u32) -> i32 {
        if self.source(source).is_none() {
            self.set_error(AL_INVALID_NAME);
            return AL_INVALID_NAME;
        }
        if let Some(target) = self.source_mut(source) {
            target.state = AL_STOPPED;
            target.processed = target.queue.len();
            target.consumed_frames = 0;
            target.carry_nanos = 0;
        }
        AL_NO_ERROR
    }

    /// `alSourcePause`: playback halts, position is kept.
    pub fn pause(&mut self, source: u32) -> i32 {
        let Some(existing) = self.source(source) else {
            self.set_error(AL_INVALID_NAME);
            return AL_INVALID_NAME;
        };
        if existing.state == AL_PLAYING {
            if let Some(target) = self.source_mut(source) {
                target.state = AL_PAUSED;
            }
        }
        AL_NO_ERROR
    }

    /// `alSourceRewind`: back to the start of the queue, `AL_INITIAL`.
    pub fn rewind(&mut self, source: u32) -> i32 {
        if self.source(source).is_none() {
            self.set_error(AL_INVALID_NAME);
            return AL_INVALID_NAME;
        }
        if let Some(target) = self.source_mut(source) {
            target.state = AL_INITIAL;
            target.processed = 0;
            target.consumed_frames = 0;
            target.carry_nanos = 0;
        }
        AL_NO_ERROR
    }

    /// `alSourcei` for the parameters that affect the queue.
    pub fn set_source_i(&mut self, source: u32, param: i32, value: i32) -> i32 {
        if self.source(source).is_none() {
            self.set_error(AL_INVALID_NAME);
            return AL_INVALID_NAME;
        }
        match param {
            AL_LOOPING => {
                if let Some(target) = self.source_mut(source) {
                    target.looping = value != 0;
                }
                AL_NO_ERROR
            }
            _ => {
                self.set_error(AL_INVALID_ENUM);
                AL_INVALID_ENUM
            }
        }
    }

    /// `alGetSourcei` for the parameters that describe the queue.
    pub fn source_param(&mut self, source: u32, param: i32) -> Option<i32> {
        let Some(existing) = self.source(source) else {
            self.set_error(AL_INVALID_NAME);
            return None;
        };
        let state = existing.state;
        let queued = existing.buffers_queued() as i32;
        let processed = existing.buffers_processed() as i32;
        let kind = existing.source_type();
        let looping = i32::from(existing.looping);
        match param {
            AL_SOURCE_STATE => Some(state),
            AL_BUFFERS_QUEUED => Some(queued),
            AL_BUFFERS_PROCESSED => Some(processed),
            AL_SOURCE_TYPE => Some(kind),
            AL_LOOPING => Some(looping),
            _ => {
                self.set_error(AL_INVALID_ENUM);
                None
            }
        }
    }

    /// Advance playback by `nanos` nanoseconds of stream time.
    ///
    /// Only playing sources consume; each one consumes its own buffers at their
    /// own frequencies, exactly, carrying sub-frame remainders between calls.
    pub fn advance(&mut self, nanos: u64) {
        if nanos == 0 {
            return;
        }
        let Self {
            buffers, sources, ..
        } = self;
        for (_, source) in sources.iter_mut() {
            if source.state != AL_PLAYING {
                continue;
            }
            advance_source(buffers, source, u128::from(nanos));
        }
    }

    /// Advance playback to an absolute monotonic clock reading, in nanoseconds.
    ///
    /// The guest glue calls this on entry to the source entry points, so queue
    /// progress follows the host clock without a separate mixer thread. A reading
    /// that goes backwards resynchronises without consuming any audio, which
    /// keeps a clock adjustment from looking like an underrun.
    pub fn advance_to(&mut self, now_nanos: u64) {
        if now_nanos > self.clock {
            let delta = now_nanos - self.clock;
            self.clock = now_nanos;
            self.advance(delta);
        } else {
            self.clock = now_nanos;
        }
    }

    /// Current clock reading this model has consumed up to.
    pub fn clock_nanos(&self) -> u64 {
        self.clock
    }

    /// Queued audio in milliseconds: the sum of the remaining duration of every
    /// entry in this source's queue that has not finished playing.
    ///
    /// Entries that count as processed are excluded, so a stopped or rewound
    /// source reports 0 ms while a paused one keeps its remaining audio.
    pub fn latency_ms(&self, source: u32) -> Option<f64> {
        let existing = self.source(source)?;
        let mut seconds = 0.0f64;
        for (index, name) in existing.queue.iter().enumerate() {
            if index < existing.processed {
                // Already played to the end: no audio left to wait for.
                continue;
            }
            let buffer = self.buffer(*name)?;
            if buffer.freq <= 0 {
                continue;
            }
            let frames = if index == existing.processed {
                buffer.frames.saturating_sub(existing.consumed_frames)
            } else {
                buffer.frames
            };
            seconds += frames as f64 / buffer.freq as f64;
        }
        Some(seconds * 1000.0)
    }

    pub fn underruns(&self, source: u32) -> Option<u64> {
        Some(self.source(source)?.underruns)
    }

    pub fn buffer_count(&self) -> usize {
        self.buffers.len()
    }

    pub fn source_count(&self) -> usize {
        self.sources.len()
    }

    /// True the first time it is called, so the caller can log the output gating
    /// exactly once.
    pub fn note_gate_logged(&mut self) -> bool {
        if self.gate_logged {
            return false;
        }
        self.gate_logged = true;
        true
    }

    pub fn note_unsupported(
        &mut self,
        selector: &str,
        on_main_thread: bool,
        call_site: u64,
    ) -> Option<String> {
        self.unsupported.record(selector, on_main_thread, call_site)
    }

    pub fn unsupported_distinct(&self) -> usize {
        self.unsupported.distinct()
    }
}

/// Consume `nanos` worth of `source`'s queue.
fn advance_source(buffers: &[(u32, Buffer)], source: &mut Source, nanos: u128) {
    let find = |name: u32| {
        buffers
            .iter()
            .find(|(id, _)| *id == name)
            .map(|(_, buffer)| buffer.clone())
    };
    // A deleted-but-still-queued buffer cannot happen through the public API
    // (deletion of a queued buffer is refused); skip defensively if it does.
    let mut time = nanos + source.carry_nanos;
    source.carry_nanos = 0;

    while time > 0 {
        let Some(name) = source.queue.get(source.processed).copied() else {
            break;
        };
        let Some(buffer) = find(name) else {
            source.processed += 1;
            source.consumed_frames = 0;
            continue;
        };
        if buffer.freq <= 0 || buffer.frames == 0 {
            source.processed += 1;
            source.consumed_frames = 0;
            continue;
        }
        let freq = u128::from(buffer.freq as u32);
        let remaining = buffer.frames.saturating_sub(source.consumed_frames) as u128;
        if remaining == 0 {
            source.processed += 1;
            source.consumed_frames = 0;
            continue;
        }
        // Nanoseconds needed to finish this buffer's remaining frames, rounded up
        // so a frame only counts as played once its whole duration has elapsed.
        let need = ceil_div(remaining * NANOS_PER_SECOND, freq);
        if time >= need {
            time -= need;
            source.processed += 1;
            source.consumed_frames = 0;
            // A looping source replays its queue instead of finishing it, so its
            // entries are never fully processed.
            if source.looping && !source.queue.is_empty() && source.processed >= source.queue.len()
            {
                source.processed = 0;
            }
        } else {
            let frames = time * freq / NANOS_PER_SECOND;
            let used = frames * NANOS_PER_SECOND / freq;
            source.consumed_frames += frames as u64;
            source.carry_nanos = time - used;
            time = 0;
        }
    }

    if !source.looping && source.processed >= source.queue.len() {
        // "A playing source will enter the AL_STOPPED state if it completes
        // playback of the last buffer in its queue." Running dry while playing is
        // exactly the underrun a streaming app has to avoid.
        source.state = AL_STOPPED;
        source.underruns += 1;
        source.carry_nanos = 0;
        source.consumed_frames = 0;
    }
}

fn ceil_div(value: u128, divisor: u128) -> u128 {
    (value + divisor - 1) / divisor
}

// ---- Ranked missing-API accounting ---------------------------------------
// Same weights as the shared missing-API log so ranks are comparable.

#[derive(Debug, Clone, Default)]
struct MissingHit {
    calls: u64,
    main_calls: u64,
    first_site: u64,
}

#[derive(Debug, Clone, Default)]
pub struct MissingTally {
    entries: Vec<(String, MissingHit)>,
}

fn impact(hit: &MissingHit) -> u64 {
    hit.calls + hit.main_calls * 4 + hit.calls
}

impl MissingTally {
    fn record(&mut self, selector: &str, on_main_thread: bool, call_site: u64) -> Option<String> {
        let first = !self.entries.iter().any(|(name, _)| name == selector);
        if first {
            self.entries.push((
                selector.to_owned(),
                MissingHit {
                    calls: 0,
                    main_calls: 0,
                    first_site: call_site,
                },
            ));
        }
        let hit = self
            .entries
            .iter_mut()
            .find(|(name, _)| name == selector)
            .map(|(_, hit)| hit)?;
        hit.calls += 1;
        if on_main_thread {
            hit.main_calls += 1;
        }
        let (calls, main_calls, first_site, score) =
            (hit.calls, hit.main_calls, hit.first_site, impact(hit));
        if !first {
            return None;
        }
        let mut ranked: Vec<(&str, u64)> = self
            .entries
            .iter()
            .map(|(name, hit)| (name.as_str(), impact(hit)))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let rank = ranked.iter().position(|(name, _)| *name == selector)?;
        Some(format!(
            "[wineglass:openal] missing-API rank #{}/{} [sel] OpenAL {selector} impact={score} calls={calls} main={main_calls} first_site=0x{first_site:x}",
            rank + 1,
            ranked.len(),
        ))
    }

    fn distinct(&self) -> usize {
        self.entries.len()
    }
}

// ---- Guest glue -----------------------------------------------------------
// The OpenAL entry points are C functions the guest imports by name, so they are
// registered as stub handlers rather than Objective-C selectors. Everything here
// is cfg'd out of the standalone test build; the core above is what the tests
// exercise, and this module is compile-checked once the patch below is applied.

#[cfg(not(wg_standalone_core))]
pub(crate) mod guest {
    use super::*;
    use crate::{FrameworkState, GuestMemory, StubOutcome};
    use std::sync::{Arc, Mutex};
    use wineglass_host::time::monotonic_nanos;
    use wineglass_runtime::stubs::{stub_handler, StubArgs, StubRegistry};

    /// Bring queue progress up to the host clock. Every entry point that reads or
    /// changes source state does this first, so an app that only polls
    /// `alGetSourcei(AL_BUFFERS_PROCESSED)` still sees buffers finish.
    fn tick(g: &mut FrameworkState) {
        g.al.advance_to(monotonic_nanos());
    }

    fn alenum(code: i32) -> StubOutcome {
        StubOutcome::Return(u64::from(code as u32))
    }

    fn read_names(mem: &GuestMemory, ptr: u64, count: usize) -> Option<Vec<u32>> {
        if count == 0 {
            return Some(Vec::new());
        }
        let mut names = Vec::with_capacity(count);
        for index in 0..count {
            let address = ptr.checked_add((index as u64).checked_mul(4)?)?;
            names.push(mem.read_u32(address).ok()?);
        }
        Some(names)
    }

    fn write_names(mem: &mut GuestMemory, ptr: u64, names: &[u32]) {
        for (index, name) in names.iter().enumerate() {
            let address = ptr + (index as u64) * 4;
            let _ = mem.write_u32(address, *name);
        }
    }

    fn log_gate(g: &mut FrameworkState) {
        if !g.al.note_gate_logged() {
            return;
        }
        eprintln!(
            "[wineglass:openal] output gated reason=no-openal-mixer-sink detail=\"buffer queues are modelled and measured; no sample is sent to the platform audio device\""
        );
    }

    fn note(g: &mut FrameworkState, selector: &str, call_site: u64, on_main: bool) {
        if let Some(line) = g.al.note_unsupported(selector, on_main, call_site) {
            eprintln!("{line}");
        }
    }

    pub fn install(registry: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
        macro_rules! handler {
            ($name:expr, |$a:ident, $mem:ident, $g:ident| $body:block) => {{
                let shared = state.clone();
                registry.register(
                    $name,
                    stub_handler(move |$a: &StubArgs<'_>, $mem: &mut GuestMemory, _| {
                        let mut guard = shared.lock().unwrap();
                        let $g = &mut *guard;
                        $body
                    }),
                );
            }};
        }

        handler!("alGetError", |a, mem, g| {
            let _ = (a, mem);
            tick(g);
            alenum(g.al.get_error())
        });

        handler!("alGenBuffers", |a, mem, g| {
            let count = a.args[0] as i32;
            if count <= 0 {
                g.al.raise(AL_INVALID_VALUE);
                return alenum(AL_INVALID_VALUE);
            }
            let names = g.al.gen_buffers(count as usize);
            if names.len() != count as usize {
                if g.al.error() == AL_NO_ERROR {
                    g.al.raise(AL_INVALID_VALUE);
                }
                return StubOutcome::Return(0);
            }
            write_names(mem, a.args[1], &names);
            alenum(AL_NO_ERROR)
        });

        handler!("alDeleteBuffers", |a, mem, g| {
            let count = a.args[0] as i32;
            if count < 0 {
                g.al.raise(AL_INVALID_VALUE);
                return StubOutcome::Return(0);
            }
            let Some(names) = read_names(mem, a.args[1], count as usize) else {
                g.al.raise(AL_INVALID_VALUE);
                return StubOutcome::Return(0);
            };
            let code = g.al.delete_buffers(&names);
            alenum(code)
        });

        handler!("alBufferData", |a, mem, g| {
            let name = a.args[0] as u32;
            let format = a.args[1] as i32;
            let size = a.args[3] as i32;
            let freq = a.args[4] as i32;
            if size < 0 {
                g.al.raise(AL_INVALID_VALUE);
                return StubOutcome::Return(0);
            }
            let data = if size == 0 {
                Vec::new()
            } else {
                match mem.read_bytes(a.args[2], size as usize) {
                    Ok(bytes) => bytes,
                    Err(_) => {
                        g.al.raise(AL_INVALID_VALUE);
                        eprintln!(
                            "[wineglass:openal] bad-data-ptr alBufferData buffer={name} ptr=0x{:x} size={size}",
                            a.args[2]
                        );
                        return StubOutcome::Return(0);
                    }
                }
            };
            let code = g.al.buffer_data(name, format, &data, freq);
            alenum(code)
        });

        handler!("alGetBufferi", |a, mem, g| {
            let name = a.args[0] as u32;
            let param = a.args[1] as i32;
            match g.al.buffer_param(name, param) {
                Some(value) => {
                    let _ = mem.write_u32(a.args[2], value as u32);
                    StubOutcome::Return(0)
                }
                None => StubOutcome::Return(0),
            }
        });

        handler!("alGenSources", |a, mem, g| {
            let count = a.args[0] as i32;
            if count <= 0 {
                g.al.raise(AL_INVALID_VALUE);
                return alenum(AL_INVALID_VALUE);
            }
            let names = g.al.gen_sources(count as usize);
            if names.len() != count as usize {
                return StubOutcome::Return(0);
            }
            write_names(mem, a.args[1], &names);
            alenum(AL_NO_ERROR)
        });

        handler!("alDeleteSources", |a, mem, g| {
            let count = a.args[0] as i32;
            if count < 0 {
                g.al.raise(AL_INVALID_VALUE);
                return StubOutcome::Return(0);
            }
            let Some(names) = read_names(mem, a.args[1], count as usize) else {
                g.al.raise(AL_INVALID_VALUE);
                return StubOutcome::Return(0);
            };
            let code = g.al.delete_sources(&names);
            alenum(code)
        });

        handler!("alSourceQueueBuffers", |a, mem, g| {
            tick(g);
            let source = a.args[0] as u32;
            let count = a.args[1] as i32;
            if count < 0 {
                g.al.raise(AL_INVALID_VALUE);
                return StubOutcome::Return(0);
            }
            let Some(names) = read_names(mem, a.args[2], count as usize) else {
                g.al.raise(AL_INVALID_VALUE);
                return StubOutcome::Return(0);
            };
            let code = g.al.queue_buffers(source, &names);
            if code == AL_NO_ERROR {
                let queued = g.al.source_param(source, AL_BUFFERS_QUEUED).unwrap_or(0);
                let latency = g.al.latency_ms(source).unwrap_or(0.0);
                eprintln!(
                    "[wineglass:openal] queue source={source} added={count} depth={queued} latency_ms={latency:.1}"
                );
                log_gate(g);
            }
            alenum(code)
        });

        handler!("alSourceUnqueueBuffers", |a, mem, g| {
            tick(g);
            let source = a.args[0] as u32;
            let count = a.args[1] as i32;
            if count < 0 {
                g.al.raise(AL_INVALID_VALUE);
                return StubOutcome::Return(0);
            }
            match g.al.unqueue_buffers(source, count as usize) {
                Ok(names) => {
                    write_names(mem, a.args[2], &names);
                    let depth = g.al.source_param(source, AL_BUFFERS_QUEUED).unwrap_or(0);
                    eprintln!(
                        "[wineglass:openal] unqueue source={source} removed={} depth={depth}",
                        names.len()
                    );
                    StubOutcome::Return(0)
                }
                Err(_) => StubOutcome::Return(0),
            }
        });

        for (name, action) in [
            ("alSourcePlay", 0u8),
            ("alSourceStop", 1),
            ("alSourcePause", 2),
            ("alSourceRewind", 3),
        ] {
            let shared = state.clone();
            registry.register(
                name,
                stub_handler(move |a: &StubArgs<'_>, _: &mut GuestMemory, _| {
                    let mut guard = shared.lock().unwrap();
                    let g = &mut *guard;
                    tick(g);
                    let source = a.args[0] as u32;
                    let code = match action {
                        0 => {
                            log_gate(g);
                            g.al.play(source)
                        }
                        1 => g.al.stop(source),
                        2 => g.al.pause(source),
                        _ => g.al.rewind(source),
                    };
                    if code == AL_NO_ERROR {
                        let state_name = g.al.source_param(source, AL_SOURCE_STATE).unwrap_or(0);
                        let underruns = g.al.underruns(source).unwrap_or(0);
                        let latency = g.al.latency_ms(source).unwrap_or(0.0);
                        let depth = g.al.source_param(source, AL_BUFFERS_QUEUED).unwrap_or(0);
                        eprintln!(
                            "[wineglass:openal] {name} source={source} state=0x{state_name:04x} depth={depth} latency_ms={latency:.1} xruns={underruns}"
                        );
                    }
                    StubOutcome::Return(0)
                }),
            );
        }

        handler!("alGetSourcei", |a, mem, g| {
            tick(g);
            let source = a.args[0] as u32;
            let param = a.args[1] as i32;
            if let Some(value) = g.al.source_param(source, param) {
                let _ = mem.write_u32(a.args[2], value as u32);
            }
            StubOutcome::Return(0)
        });

        handler!("alSourcei", |a, mem, g| {
            let source = a.args[0] as u32;
            let param = a.args[1] as i32;
            let value = a.args[2] as i32;
            if param == AL_LOOPING {
                let code = g.al.set_source_i(source, param, value);
                return alenum(code);
            }
            // Anything else (AL_BUFFER static playback, distance model inputs) is
            // not modelled; say so instead of silently doing nothing.
            note(
                g,
                &format!("alSourcei:0x{param:04x}"),
                a.call_site,
                a.on_main_thread,
            );
            let _ = (mem, value);
            alenum(g.al.get_error())
        });

        for name in [
            "alSourcef",
            "alSourcefv",
            "alSource3f",
            "alSource3fv",
            "alSourcePlayv",
            "alSourceStopv",
            "alSourcePausev",
            "alSourceRewindv",
            "alGetSourcef",
            "alGetSource3f",
            "alGetSourcefv",
            "alListenerf",
            "alListener3f",
            "alListenerfv",
            "alListeneri",
            "alGetListenerf",
            "alGetListener3f",
            "alGetListenerfv",
            "alDistanceModel",
            "alDopplerFactor",
            "alDopplerVelocity",
            "alSpeedOfSound",
        ] {
            let shared = state.clone();
            registry.register(
                name,
                stub_handler(move |a: &StubArgs<'_>, _: &mut GuestMemory, _| {
                    let mut guard = shared.lock().unwrap();
                    let g = &mut *guard;
                    note(g, name, a.call_site, a.on_main_thread);
                    StubOutcome::Return(0)
                }),
            );
        }

        // Context management: a device and context exist from the API's point of
        // view so a guest can create buffers and queue them, but no sample ever
        // reaches hardware, which the gate line states once.
        handler!("alcOpenDevice", |a, mem, g| {
            let _ = (a, mem);
            log_gate(g);
            StubOutcome::Return(1)
        });
        for (name, value) in [
            ("alcCloseDevice", 1u64),
            ("alcCreateContext", 2),
            ("alcMakeContextCurrent", 1),
            ("alcGetError", 0),
        ] {
            let shared = state.clone();
            registry.register(
                name,
                stub_handler(move |_: &StubArgs<'_>, _: &mut GuestMemory, _| {
                    let _guard = shared.lock().unwrap();
                    StubOutcome::Return(value)
                }),
            );
        }
        for name in ["alcGetString", "alcGetIntegerv", "alcGetContextsDevice"] {
            let shared = state.clone();
            registry.register(
                name,
                stub_handler(move |a: &StubArgs<'_>, _: &mut GuestMemory, _| {
                    let mut guard = shared.lock().unwrap();
                    let g = &mut *guard;
                    note(g, name, a.call_site, a.on_main_thread);
                    StubOutcome::Return(0)
                }),
            );
        }
    }
}

#[cfg(not(wg_standalone_core))]
pub(super) use guest::install;

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with_buffers(specs: &[(u64, i32, i32)]) -> (AlState, Vec<u32>) {
        let mut state = AlState::new();
        let names = state.gen_buffers(specs.len());
        assert_eq!(names.len(), specs.len());
        for (name, (frames, freq, format)) in names.iter().zip(specs.iter()) {
            let bytes = vec![0u8; (*frames as usize) * frame_size(*format).unwrap() as usize];
            assert_eq!(
                state.buffer_data(*name, *format, &bytes, *freq),
                AL_NO_ERROR,
                "buffer_data for {name}"
            );
        }
        (state, names)
    }

    fn ms(value_nanos: u64) -> u64 {
        value_nanos / 1_000_000
    }

    #[test]
    fn queue_marks_source_streaming_and_counts_queued() {
        let (mut state, buffers) = state_with_buffers(&[
            (1000, 1000, AL_FORMAT_MONO16),
            (1000, 1000, AL_FORMAT_MONO16),
        ]);
        let source = state.gen_sources(1)[0];
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_INITIAL)
        );
        assert_eq!(
            state.source_param(source, AL_SOURCE_TYPE),
            Some(AL_UNDETERMINED)
        );
        assert_eq!(state.source_param(source, AL_BUFFERS_QUEUED), Some(0));
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(0));

        assert_eq!(state.queue_buffers(source, &buffers), AL_NO_ERROR);
        assert_eq!(state.source_param(source, AL_BUFFERS_QUEUED), Some(2));
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(0));
        assert_eq!(
            state.source_param(source, AL_SOURCE_TYPE),
            Some(AL_STREAMING)
        );
        // Queuing does not start playback.
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_INITIAL)
        );
        println!(
            "measured queue: queued=2 processed=0 type=AL_STREAMING state=AL_INITIAL latency_ms={:.1}",
            state.latency_ms(source).unwrap()
        );
    }

    #[test]
    fn playback_processes_buffers_in_order() {
        let (mut state, buffers) = state_with_buffers(&[
            (1000, 1000, AL_FORMAT_MONO16),
            (1000, 1000, AL_FORMAT_MONO16),
            (1000, 1000, AL_FORMAT_MONO16),
        ]);
        let source = state.gen_sources(1)[0];
        state.queue_buffers(source, &buffers);
        assert_eq!(state.play(source), AL_NO_ERROR);
        assert_eq!(state.latency_ms(source), Some(3000.0));

        state.advance(500_000_000);
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(0));
        assert_eq!(state.latency_ms(source), Some(2500.0));
        let played = state.source(source).unwrap().consumed_frames;
        assert_eq!(played, 500, "half of a 1000-frame buffer after 500 ms");

        state.advance(500_000_000);
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(1));
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_PLAYING)
        );
        assert_eq!(state.latency_ms(source), Some(2000.0));

        state.advance(2_000_000_000);
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_STOPPED)
        );
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(3));
        assert_eq!(state.error(), AL_NO_ERROR);
        println!(
            "measured drain: processed=3 latency_ms={:.1} underruns={}",
            state.latency_ms(source).unwrap(),
            state.underruns(source).unwrap()
        );
    }

    #[test]
    fn sub_frame_time_is_carried_between_calls() {
        // 4410 frames at 44100 Hz is exactly 100 ms; 1 ms advances are 44.1
        // frames each, so only a carried remainder reaches the exact total.
        let (mut state, buffers) = state_with_buffers(&[(4410, 44100, AL_FORMAT_STEREO16)]);
        let source = state.gen_sources(1)[0];
        state.queue_buffers(source, &buffers);
        state.play(source);
        for _ in 0..100 {
            state.advance(1_000_000);
        }
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(1));
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_STOPPED)
        );
        println!(
            "measured carry: 100 x {} ms advances on 4410 frames @44100 Hz -> processed=1 (44 frames/call without carry would leave 10 frames)",
            ms(1_000_000)
        );
    }

    #[test]
    fn pause_stops_consumption_and_play_resumes() {
        let (mut state, buffers) = state_with_buffers(&[(1000, 1000, AL_FORMAT_MONO16)]);
        let source = state.gen_sources(1)[0];
        state.queue_buffers(source, &buffers);
        state.play(source);
        state.advance(300_000_000);
        assert_eq!(state.pause(source), AL_NO_ERROR);
        assert_eq!(state.source_param(source, AL_SOURCE_STATE), Some(AL_PAUSED));
        state.advance(5_000_000_000);
        assert_eq!(state.latency_ms(source), Some(700.0));
        assert_eq!(state.underruns(source), Some(0));

        state.play(source);
        state.advance(700_000_000);
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(1));
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_STOPPED)
        );
    }

    #[test]
    fn play_on_playing_source_restarts_from_beginning() {
        let (mut state, buffers) = state_with_buffers(&[(1000, 1000, AL_FORMAT_MONO16)]);
        let source = state.gen_sources(1)[0];
        state.queue_buffers(source, &buffers);
        state.play(source);
        state.advance(600_000_000);
        assert_eq!(state.latency_ms(source), Some(400.0));
        // Programmer's Guide: playing an already playing source restarts it.
        state.play(source);
        assert_eq!(state.latency_ms(source), Some(1000.0));
        state.advance(1_000_000_000);
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(1));
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_STOPPED)
        );
    }

    #[test]
    fn stop_marks_everything_processed_and_unqueue_drains() {
        let (mut state, buffers) = state_with_buffers(&[
            (1000, 1000, AL_FORMAT_MONO16),
            (1000, 1000, AL_FORMAT_MONO16),
            (1000, 1000, AL_FORMAT_MONO16),
        ]);
        let source = state.gen_sources(1)[0];
        state.queue_buffers(source, &buffers);
        state.play(source);
        state.advance(1_200_000_000);
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(1));
        assert_eq!(state.stop(source), AL_NO_ERROR);
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_STOPPED)
        );
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(3));
        // A stopped source has nothing left to wait for: every entry counts as
        // processed, so the queued-audio measure is 0 ms even though the queue
        // still holds three buffers.
        assert_eq!(state.source_param(source, AL_BUFFERS_QUEUED), Some(3));
        assert_eq!(state.latency_ms(source), Some(0.0));

        assert_eq!(state.unqueue_buffers(source, 4), Err(AL_INVALID_VALUE));
        assert_eq!(state.get_error(), AL_INVALID_VALUE);
        assert_eq!(state.get_error(), AL_NO_ERROR, "get_error clears");

        assert_eq!(state.unqueue_buffers(source, 3), Ok(buffers.clone()));
        assert_eq!(state.source_param(source, AL_BUFFERS_QUEUED), Some(0));
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(0));
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_INITIAL)
        );
        assert_eq!(
            state.source_param(source, AL_SOURCE_TYPE),
            Some(AL_UNDETERMINED)
        );
        // With the queue empty the buffers are deletable again.
        assert_eq!(state.delete_buffers(&buffers), AL_NO_ERROR);
        assert_eq!(state.buffer_count(), 0);
    }

    #[test]
    fn unqueue_refuses_more_than_processed_and_removes_in_order() {
        let (mut state, buffers) = state_with_buffers(&[
            (1000, 1000, AL_FORMAT_MONO16),
            (1000, 1000, AL_FORMAT_MONO16),
            (1000, 1000, AL_FORMAT_MONO16),
        ]);
        let source = state.gen_sources(1)[0];
        state.queue_buffers(source, &buffers);
        state.play(source);
        state.advance(1_000_000_000);
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(1));
        assert_eq!(state.unqueue_buffers(source, 1), Ok(vec![buffers[0]]));
        assert_eq!(state.source_param(source, AL_BUFFERS_QUEUED), Some(2));
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(0));
        assert_eq!(state.unqueue_buffers(source, 1), Err(AL_INVALID_VALUE));
        assert_eq!(state.get_error(), AL_INVALID_VALUE);
        assert_eq!(state.source_param(source, AL_BUFFERS_QUEUED), Some(2));
        state.advance(1_000_000_000);
        assert_eq!(state.unqueue_buffers(source, 1), Ok(vec![buffers[1]]));
        println!(
            "measured unqueue: removed [{}] then [{}] in queue order, excess refused with AL_INVALID_VALUE",
            buffers[0], buffers[1]
        );
    }

    #[test]
    fn underrun_counts_only_when_playing_dries_up() {
        // 960 frames at 48000 Hz = exactly 20 ms per buffer.
        let (mut state, buffers) = state_with_buffers(&[
            (960, 48000, AL_FORMAT_STEREO16),
            (960, 48000, AL_FORMAT_STEREO16),
            (960, 48000, AL_FORMAT_STEREO16),
            (960, 48000, AL_FORMAT_STEREO16),
        ]);
        let source = state.gen_sources(1)[0];
        state.queue_buffers(source, &buffers[0..2]);
        let mut queued = 2usize;
        assert_eq!(state.latency_ms(source), Some(40.0));
        state.play(source);

        // Ten 20 ms cycles, refilling in time: no underrun may be counted.
        let mut replaced = 0usize;
        for cycle in 0..10 {
            state.advance(20_000_000);
            assert_eq!(
                state.source_param(source, AL_SOURCE_STATE),
                Some(AL_PLAYING),
                "cycle {cycle} must still be playing"
            );
            state.unqueue_buffers(source, 1).unwrap();
            queued -= 1;
            let next = buffers[2 + (cycle % 2)];
            state.queue_buffers(source, &[next]);
            queued += 1;
            replaced += 1;
            assert_eq!(
                state.source_param(source, AL_BUFFERS_QUEUED),
                Some(queued as i32)
            );
        }
        assert_eq!(state.underruns(source), Some(0));
        // Each cycle unqueues the buffer it just consumed, so nothing is left
        // processed at the end of a cycle.
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(0));
        println!(
            "measured streaming: {replaced} buffers replaced over {} ms of stream, underruns=0, depth={} buffers, latency_ms={:.1}",
            10 * ms(20_000_000),
            state.source_param(source, AL_BUFFERS_QUEUED).unwrap(),
            state.latency_ms(source).unwrap()
        );

        // Now let it run dry: one 20 ms buffer finishes, the next one runs out
        // 1 ms before the end of the following 20 ms.
        assert_eq!(state.source_param(source, AL_BUFFERS_QUEUED), Some(2));
        state.advance(20_000_000);
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_PLAYING)
        );
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(1));
        state.advance(19_000_000);
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_PLAYING)
        );
        assert_eq!(state.underruns(source), Some(0));
        state.advance(1_000_000);
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_STOPPED)
        );
        assert_eq!(state.underruns(source), Some(1));
        // Advancing further must not count the same underrun twice.
        state.advance(1_000_000_000);
        assert_eq!(state.underruns(source), Some(1));
        println!(
            "measured xrun: underruns={} after drying up, still {} after 1000 ms more",
            state.underruns(source).unwrap(),
            state.underruns(source).unwrap()
        );
    }

    #[test]
    fn clock_readings_drive_playback_exactly() {
        let (mut state, buffers) = state_with_buffers(&[(4410, 44100, AL_FORMAT_STEREO16)]);
        let source = state.gen_sources(1)[0];
        state.queue_buffers(source, &buffers);
        state.play(source);
        state.advance_to(50_000_000);
        assert_eq!(state.latency_ms(source), Some(50.0));
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(0));
        // A clock that jumps backwards must not consume audio or fake an underrun.
        state.advance_to(10_000_000);
        assert_eq!(state.latency_ms(source), Some(50.0));
        assert_eq!(state.underruns(source), Some(0));
        state.advance_to(100_000_000);
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(1));
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_STOPPED)
        );
        assert_eq!(state.clock_nanos(), 100_000_000);
        println!(
            "measured clock: 0 -> 50 ms -> 10 ms (backwards) -> 100 ms consumed a 100 ms buffer exactly once, xruns=1"
        );
    }

    #[test]
    fn looping_source_never_fully_processes_its_queue() {
        let (mut state, buffers) = state_with_buffers(&[(1000, 1000, AL_FORMAT_MONO16)]);
        let source = state.gen_sources(1)[0];
        state.queue_buffers(source, &buffers);
        assert_eq!(state.set_source_i(source, AL_LOOPING, 1), AL_NO_ERROR);
        assert_eq!(state.source_param(source, AL_LOOPING), Some(1));
        state.play(source);
        // Five full loops of a 1000 ms buffer.
        state.advance(5_000_000_000);
        assert_eq!(
            state.source_param(source, AL_SOURCE_STATE),
            Some(AL_PLAYING)
        );
        assert_eq!(state.source_param(source, AL_BUFFERS_PROCESSED), Some(0));
        assert_eq!(state.underruns(source), Some(0));
        assert_eq!(state.latency_ms(source), Some(1000.0));
        println!("measured looping: 5 x 1000 ms played, processed=0, underruns=0, loop restarts=5");
    }

    #[test]
    fn buffer_data_frame_math_and_queries() {
        let (mut state, buffers) = state_with_buffers(&[
            (44100, 44100, AL_FORMAT_STEREO16),
            (800, 22050, AL_FORMAT_MONO8),
        ]);
        assert_eq!(state.buffer(buffers[0]).unwrap().frames, 44100);
        assert_eq!(state.buffer(buffers[0]).unwrap().bytes, 44100 * 4);
        assert_eq!(state.buffer_param(buffers[0], AL_SIZE), Some(44100 * 4));
        assert_eq!(state.buffer_param(buffers[0], AL_FREQUENCY), Some(44100));
        assert_eq!(state.buffer_param(buffers[0], AL_BITS), Some(16));
        assert_eq!(state.buffer_param(buffers[0], AL_CHANNELS), Some(2));
        assert_eq!(state.buffer_param(buffers[1], AL_BITS), Some(8));
        assert_eq!(state.buffer_param(buffers[1], AL_CHANNELS), Some(1));

        let source = state.gen_sources(1)[0];
        state.queue_buffers(source, &[buffers[0]]);
        assert_eq!(state.latency_ms(source), Some(1000.0));

        // A format this model does not know is refused rather than guessed at.
        assert_eq!(
            state.buffer_data(buffers[0], 0x9999, &[0u8; 100], 44100),
            AL_INVALID_ENUM
        );
        assert_eq!(state.get_error(), AL_INVALID_ENUM);
        assert_eq!(
            state.buffer_data(buffers[0], AL_FORMAT_MONO16, &[0u8; 100], 0),
            AL_INVALID_VALUE
        );
        assert_eq!(state.get_error(), AL_INVALID_VALUE);
        assert_eq!(
            state.retained_bytes(),
            44100 * 4 + 800,
            "sample data retained"
        );
        // The failed writes left the buffer untouched.
        assert_eq!(state.buffer(buffers[0]).unwrap().freq, 44100);
        println!(
            "measured formats: STEREO16 {} bytes -> {} frames, MONO8 800 bytes -> {} frames",
            44100 * 4,
            state.buffer(buffers[0]).unwrap().frames,
            state.buffer(buffers[1]).unwrap().frames
        );
    }

    #[test]
    fn deleting_a_queued_buffer_is_refused() {
        let (mut state, buffers) = state_with_buffers(&[(1000, 1000, AL_FORMAT_MONO16)]);
        let source = state.gen_sources(1)[0];
        state.queue_buffers(source, &buffers);
        assert_eq!(state.delete_buffers(&buffers), AL_INVALID_OPERATION);
        assert_eq!(state.get_error(), AL_INVALID_OPERATION);
        assert_eq!(state.buffer_count(), 1);
        // Unqueuing is only possible for processed entries, so stop first.
        state.stop(source);
        assert_eq!(state.unqueue_buffers(source, 1), Ok(buffers.clone()));
        state.play(source);
        state.stop(source);
        assert_eq!(state.delete_buffers(&buffers), AL_NO_ERROR);
        assert_eq!(state.buffer_count(), 0);
    }

    #[test]
    fn unknown_names_and_enums_report_the_documented_errors() {
        let mut state = AlState::new();
        assert_eq!(state.play(99), AL_INVALID_NAME);
        assert_eq!(state.get_error(), AL_INVALID_NAME);
        let source = state.gen_sources(1)[0];
        assert_eq!(state.set_source_i(source, AL_FREQUENCY, 1), AL_INVALID_ENUM);
        assert_eq!(state.get_error(), AL_INVALID_ENUM);
        assert_eq!(state.source_param(source, AL_SIZE), None);
        assert_eq!(state.get_error(), AL_INVALID_ENUM);
        assert_eq!(state.queue_buffers(source, &[77]), AL_INVALID_NAME);
        assert_eq!(state.get_error(), AL_INVALID_NAME);
    }

    #[test]
    fn missing_api_ranking_is_ordered_by_impact() {
        let mut state = AlState::new();
        let first = state
            .note_unsupported("alSource3f", false, 0x1000)
            .expect("first record emits a line");
        assert!(first.contains("rank #1/1"), "{first}");
        let second = state
            .note_unsupported("alSourcef", true, 0x2000)
            .expect("second distinct selector emits a line");
        // One main-thread call: impact = 1 + 4*1 + 1 = 6, ahead of alSource3f's 2.
        assert!(second.contains("rank #1/2"), "{second}");
        assert!(second.contains("impact=6"), "{second}");
        assert!(second.contains("main=1"), "{second}");
        // Repeats of a known selector only update the tally.
        assert!(state.note_unsupported("alSourcef", true, 0x2000).is_none());
        assert_eq!(state.unsupported_distinct(), 2);
        println!("measured missing-API ranking: {first} | {second}");
    }

    #[test]
    fn output_gate_is_announced_once() {
        let mut state = AlState::new();
        assert!(state.note_gate_logged());
        assert!(!state.note_gate_logged());
    }
}
