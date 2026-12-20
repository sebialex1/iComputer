//! Bounded host-side Float32 PCM transport, independent of any output device.
//! The guest/emulator produces frames; a future device callback consumes them
//! without allocating, taking a mutex, or touching guest state.
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

pub const MAX_RING_FRAMES: usize = 65_536;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PcmFormat {
    sample_rate: u32,
    channels: u16,
}

impl PcmFormat {
    /// This first output transport handles mono or stereo interleaved Float32.
    pub fn new(sample_rate: u32, channels: u16) -> Result<Self, AudioOutputError> {
        if !(8_000..=192_000).contains(&sample_rate) {
            return Err(AudioOutputError::SampleRate(sample_rate));
        }
        if !(1..=2).contains(&channels) {
            return Err(AudioOutputError::Channels(channels));
        }
        Ok(Self {
            sample_rate,
            channels,
        })
    }

    pub const fn sample_rate(self) -> u32 {
        self.sample_rate
    }

    pub const fn channels(self) -> u16 {
        self.channels
    }

    fn whole_frames(self, samples: usize) -> Result<usize, AudioOutputError> {
        let channels = usize::from(self.channels);
        if samples % channels != 0 {
            return Err(AudioOutputError::PartialFrame {
                samples,
                channels: self.channels,
            });
        }
        Ok(samples / channels)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AudioOutputError {
    SampleRate(u32),
    Channels(u16),
    Capacity(usize),
    PartialFrame { samples: usize, channels: u16 },
    NonFiniteSample { index: usize },
    ConsumerClosed,
}

impl fmt::Display for AudioOutputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::SampleRate(hz) => write!(f, "unsupported PCM sample rate: {hz} Hz"),
            Self::Channels(channels) => write!(f, "unsupported PCM channel count: {channels}"),
            Self::Capacity(frames) => write!(
                f,
                "PCM capacity must be in 1..={MAX_RING_FRAMES}, got {frames}"
            ),
            Self::PartialFrame { samples, channels } => write!(
                f,
                "{samples} interleaved samples do not form whole {channels}-channel frames"
            ),
            Self::NonFiniteSample { index } => write!(f, "PCM sample {index} is not finite"),
            Self::ConsumerClosed => write!(f, "PCM output consumer is closed"),
        }
    }
}

impl std::error::Error for AudioOutputError {}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PushReport {
    pub written_frames: usize,
    /// An unwritten suffix of the input; previous pending audio was retained.
    pub dropped_frames: usize,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PullReport {
    pub read_frames: usize,
    /// A zero-filled suffix; callers must not pass stale endpoint buffer data.
    pub silence_frames: usize,
}

struct Shared {
    format: PcmFormat,
    capacity_frames: usize,
    index_mask: usize,
    samples: Box<[AtomicU32]>,
    published_write: AtomicUsize,
    published_read: AtomicUsize,
    underrun_frames: AtomicU64,
    producer_open: AtomicBool,
    consumer_open: AtomicBool,
}

/// A read-only diagnostic handle. It can outlive the producer/consumer to
/// collect the final device report without changing either endpoint's state.
pub struct PcmDiagnostics(Arc<Shared>);

impl PcmDiagnostics {
    /// Frames replaced by transport underrun silence while the producer was
    /// connected. Guest-delivered zero PCM and end-of-stream padding are excluded.
    pub fn underrun_frames(&self) -> u64 {
        self.0.underrun_frames.load(Ordering::Relaxed)
    }
}

/// Single producer, normally owned by the guest thread. Not Clone.
pub struct PcmProducer {
    shared: Arc<Shared>,
    write: usize,
}

/// Single consumer, normally owned by the future host audio pump. Not Clone.
pub struct PcmConsumer {
    shared: Arc<Shared>,
    read: usize,
}

/// Allocate a bounded FIFO with an exact logical capacity in *frames*.
/// This allocates sample storage only; it does not open or advertise a device.
pub fn pcm_ring(
    format: PcmFormat,
    capacity_frames: usize,
) -> Result<(PcmProducer, PcmConsumer), AudioOutputError> {
    if !(1..=MAX_RING_FRAMES).contains(&capacity_frames) {
        return Err(AudioOutputError::Capacity(capacity_frames));
    }
    // A power-of-two backing index works even when absolute usize cursors
    // wrap. The caller still gets precisely the requested logical capacity.
    let physical = capacity_frames.next_power_of_two();
    let shared = Arc::new(Shared {
        format,
        capacity_frames,
        index_mask: physical - 1,
        samples: (0..physical * usize::from(format.channels()))
            .map(|_| AtomicU32::new(0))
            .collect(),
        published_write: AtomicUsize::new(0),
        published_read: AtomicUsize::new(0),
        underrun_frames: AtomicU64::new(0),
        producer_open: AtomicBool::new(true),
        consumer_open: AtomicBool::new(true),
    });
    Ok((
        PcmProducer {
            shared: shared.clone(),
            write: 0,
        },
        PcmConsumer { shared, read: 0 },
    ))
}

impl PcmProducer {
    pub fn format(&self) -> PcmFormat {
        self.shared.format
    }

    pub fn capacity_frames(&self) -> usize {
        self.shared.capacity_frames
    }

    pub fn diagnostics(&self) -> PcmDiagnostics {
        PcmDiagnostics(self.shared.clone())
    }

    pub fn consumer_open(&self) -> bool {
        self.shared.consumer_open.load(Ordering::Acquire)
    }

    pub fn free_frames(&self) -> usize {
        let read = self.shared.published_read.load(Ordering::Acquire);
        let occupied = self.write.wrapping_sub(read);
        debug_assert!(occupied <= self.capacity_frames());
        self.capacity_frames() - occupied
    }

    /// Enqueue a prefix of whole frames without waiting. Finite Float32 samples
    /// are preserved (endpoint format conversion may clip independently). A
    /// non-finite value in the accepted prefix rejects it before any publish;
    /// the overflow suffix is not inspected.
    pub fn try_push(&mut self, input: &[f32]) -> Result<PushReport, AudioOutputError> {
        let frames = self.format().whole_frames(input.len())?;
        if !self.consumer_open() {
            return Err(AudioOutputError::ConsumerClosed);
        }
        let written_frames = frames.min(self.free_frames());
        let channels = usize::from(self.format().channels());
        let accepted = &input[..written_frames * channels];
        if let Some(index) = accepted.iter().position(|sample| !sample.is_finite()) {
            return Err(AudioOutputError::NonFiniteSample { index });
        }
        for (frame, input) in accepted.chunks_exact(channels).enumerate() {
            let slot = (self.write.wrapping_add(frame) & self.shared.index_mask) * channels;
            for (dst, sample) in self.shared.samples[slot..slot + channels].iter().zip(input) {
                dst.store(sample.to_bits(), Ordering::Relaxed);
            }
        }
        if written_frames != 0 {
            self.write = self.write.wrapping_add(written_frames);
            // Publish only after every channel of every complete frame.
            self.shared
                .published_write
                .store(self.write, Ordering::Release);
        }
        Ok(PushReport {
            written_frames,
            dropped_frames: frames - written_frames,
        })
    }
}

impl Drop for PcmProducer {
    fn drop(&mut self) {
        self.shared.producer_open.store(false, Ordering::Release);
    }
}

impl PcmConsumer {
    pub fn format(&self) -> PcmFormat {
        self.shared.format
    }

    pub fn producer_open(&self) -> bool {
        self.shared.producer_open.load(Ordering::Acquire)
    }

    pub fn available_frames(&self) -> usize {
        let write = self.shared.published_write.load(Ordering::Acquire);
        let available = write.wrapping_sub(self.read);
        debug_assert!(available <= self.shared.capacity_frames);
        available
    }

    /// Read whole frames into a caller-owned endpoint buffer and fill any
    /// underrun with silence. Pending PCM can still drain after producer drop.
    pub fn read_into(&mut self, output: &mut [f32]) -> Result<PullReport, AudioOutputError> {
        let frames = self.format().whole_frames(output.len())?;
        let read_frames = frames.min(self.available_frames());
        let channels = usize::from(self.format().channels());
        let (prefix, underrun) = output.split_at_mut(read_frames * channels);
        for (frame, output) in prefix.chunks_exact_mut(channels).enumerate() {
            let slot = (self.read.wrapping_add(frame) & self.shared.index_mask) * channels;
            for (sample, src) in output
                .iter_mut()
                .zip(&self.shared.samples[slot..slot + channels])
            {
                *sample = f32::from_bits(src.load(Ordering::Relaxed));
            }
        }
        if read_frames != 0 {
            self.read = self.read.wrapping_add(read_frames);
            // Do not let the producer overwrite a slot until all its channels
            // have been read.
            self.shared
                .published_read
                .store(self.read, Ordering::Release);
        }
        underrun.fill(0.0);
        let silence_frames = frames - read_frames;
        if silence_frames != 0 && self.producer_open() {
            self.shared
                .underrun_frames
                .fetch_add(silence_frames as u64, Ordering::Relaxed);
        }
        Ok(PullReport {
            read_frames,
            silence_frames,
        })
    }
}

impl Drop for PcmConsumer {
    fn drop(&mut self) {
        self.shared.consumer_open.store(false, Ordering::Release);
    }
}

/// Device-buffer sizing policy shared by the Android AAudio output. Kept pure
/// (no FFI) so it is unit-tested on desktop.
pub mod sizing {
    /// Bounds for the device buffer capacity requested from the host audio API.
    pub const MIN_CAPACITY_FRAMES: i32 = 64;
    pub const MAX_CAPACITY_FRAMES: i32 = 8192;

    /// Capacity to request: the caller's cushion clamped to sane bounds.
    pub fn capacity_frames(requested: usize) -> i32 {
        requested.clamp(MIN_CAPACITY_FRAMES as usize, MAX_CAPACITY_FRAMES as usize) as i32
    }

    /// Starting buffer size: two bursts (double buffering), never below one
    /// burst and never above the capacity. An unknown burst (<= 0) falls back
    /// to half the capacity so the stream still starts with a usable cushion.
    pub fn initial_buffer_frames(burst: i32, capacity: i32) -> i32 {
        let capacity = capacity.max(1);
        if burst <= 0 {
            return (capacity / 2).max(1);
        }
        burst.saturating_mul(2).clamp(burst.min(capacity), capacity)
    }

    /// Grows the device buffer one burst at a time whenever new underruns
    /// (xruns) are reported, up to the capacity. It never shrinks: audible
    /// glitches cost more than a few milliseconds of latency.
    #[derive(Debug, Clone)]
    pub struct BufferTuner {
        current: i32,
        max: i32,
        step: i32,
        seen_xruns: i32,
    }

    impl BufferTuner {
        pub fn new(current: i32, max: i32, burst: i32) -> Self {
            let max = max.max(1);
            Self {
                current: current.clamp(1, max),
                max,
                step: if burst > 0 { burst } else { (max / 8).max(1) },
                seen_xruns: 0,
            }
        }

        pub fn current(&self) -> i32 {
            self.current
        }

        /// Feed the stream's cumulative xrun count; returns the new buffer
        /// size to apply when it should grow.
        pub fn observe(&mut self, xruns: i32) -> Option<i32> {
            if xruns <= self.seen_xruns {
                return None;
            }
            self.seen_xruns = xruns;
            if self.current >= self.max {
                return None;
            }
            self.current = self.current.saturating_add(self.step).min(self.max);
            Some(self.current)
        }
    }

    /// Output latency in frames from a presentation timestamp: the frame
    /// `position` was presented at `time_ns`; extrapolate to `now_ns` and
    /// compare with the frames the app has written. Clamped at zero.
    pub fn output_latency_frames(
        frames_written: i64,
        position: i64,
        time_ns: i64,
        now_ns: i64,
        sample_rate: i64,
    ) -> i64 {
        let elapsed_frames =
            (now_ns.saturating_sub(time_ns)).saturating_mul(sample_rate) / 1_000_000_000;
        frames_written
            .saturating_sub(position.saturating_add(elapsed_frames))
            .max(0)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn capacity_is_clamped() {
            assert_eq!(capacity_frames(0), 64);
            assert_eq!(capacity_frames(2048), 2048);
            assert_eq!(capacity_frames(1_000_000), 8192);
        }

        #[test]
        fn initial_buffer_is_double_burst_within_capacity() {
            assert_eq!(initial_buffer_frames(192, 4096), 384);
            assert_eq!(initial_buffer_frames(192, 256), 256);
            assert_eq!(initial_buffer_frames(512, 256), 256);
            assert_eq!(initial_buffer_frames(0, 4096), 2048);
            assert_eq!(initial_buffer_frames(-5, 1), 1);
        }

        #[test]
        fn tuner_grows_by_burst_only_on_new_xruns_and_caps() {
            let mut t = BufferTuner::new(384, 1024, 192);
            assert_eq!(t.observe(0), None);
            assert_eq!(t.observe(1), Some(576));
            assert_eq!(t.observe(1), None);
            assert_eq!(t.observe(5), Some(768));
            assert_eq!(t.observe(6), Some(960));
            assert_eq!(t.observe(7), Some(1024));
            assert_eq!(t.observe(8), None);
            assert_eq!(t.current(), 1024);
        }

        #[test]
        fn latency_extrapolates_and_clamps() {
            // 48 kHz, 10 ms after the timestamp 480 more frames were played.
            assert_eq!(
                output_latency_frames(10_000, 9_000, 0, 10_000_000, 48_000),
                520
            );
            assert_eq!(
                output_latency_frames(10_000, 9_900, 0, 100_000_000, 48_000),
                0
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_non_power_of_two_stereo_capacity_and_silent_underrun() {
        let format = PcmFormat::new(48_000, 2).unwrap();
        let (mut tx, mut rx) = pcm_ring(format, 3).unwrap();
        assert_eq!(tx.capacity_frames(), 3);
        assert_eq!(tx.try_push(&[1., -1., 2., -2.]).unwrap().written_frames, 2);
        assert_eq!(
            tx.try_push(&[3., -3., 4., -4.]).unwrap(),
            PushReport {
                written_frames: 1,
                dropped_frames: 1
            }
        );
        assert_eq!(tx.free_frames(), 0);
        let mut first = [0.; 4];
        assert_eq!(rx.read_into(&mut first).unwrap().read_frames, 2);
        assert_eq!(first, [1., -1., 2., -2.]);
        assert_eq!(tx.try_push(&[5., -5., 6., -6.]).unwrap().written_frames, 2);
        let mut tail = [99.; 8];
        assert_eq!(
            rx.read_into(&mut tail).unwrap(),
            PullReport {
                read_frames: 3,
                silence_frames: 1
            }
        );
        assert_eq!(tail, [3., -3., 5., -5., 6., -6., 0., 0.]);
        assert_eq!(rx.available_frames(), 0);
    }

    #[test]
    fn invalid_formats_and_partial_or_nonfinite_samples_do_not_mutate() {
        assert_eq!(PcmFormat::new(0, 2), Err(AudioOutputError::SampleRate(0)));
        assert_eq!(
            PcmFormat::new(48_000, 8),
            Err(AudioOutputError::Channels(8))
        );
        let f = PcmFormat::new(48_000, 2).unwrap();
        assert!(matches!(pcm_ring(f, 0), Err(AudioOutputError::Capacity(0))));
        assert!(matches!(
            pcm_ring(f, MAX_RING_FRAMES + 1),
            Err(AudioOutputError::Capacity(_))
        ));
        let (mut tx, mut rx) = pcm_ring(f, 2).unwrap();
        assert_eq!(
            tx.try_push(&[1.]),
            Err(AudioOutputError::PartialFrame {
                samples: 1,
                channels: 2
            })
        );
        assert_eq!(
            tx.try_push(&[1., 2., 3., f32::NAN]),
            Err(AudioOutputError::NonFiniteSample { index: 3 })
        );
        assert_eq!(rx.available_frames(), 0);
        assert_eq!(tx.try_push(&[1., 2.]).unwrap().written_frames, 1);
        let mut bad = [123.; 1];
        assert!(rx.read_into(&mut bad).is_err());
        assert_eq!(bad, [123.]);
        assert_eq!(rx.available_frames(), 1);
    }

    #[test]
    fn absolute_cursor_wrap_preserves_order() {
        let (mut tx, mut rx) = pcm_ring(PcmFormat::new(44_100, 1).unwrap(), 3).unwrap();
        let near_wrap = usize::MAX - 1;
        tx.write = near_wrap;
        rx.read = near_wrap;
        tx.shared
            .published_write
            .store(near_wrap, Ordering::Relaxed);
        tx.shared.published_read.store(near_wrap, Ordering::Relaxed);
        assert_eq!(tx.try_push(&[1., 2., 3.]).unwrap().written_frames, 3);
        let mut frames = [0.; 3];
        assert_eq!(rx.read_into(&mut frames).unwrap().read_frames, 3);
        assert_eq!(frames, [1., 2., 3.]);
        assert_eq!(tx.free_frames(), 3);
    }

    #[test]
    fn disconnect_is_explicit_and_producer_drop_still_drains() {
        let format = PcmFormat::new(48_000, 1).unwrap();
        let (mut tx, rx) = pcm_ring(format, 2).unwrap();
        drop(rx);
        assert_eq!(tx.try_push(&[1.]), Err(AudioOutputError::ConsumerClosed));
        let (mut tx, mut rx) = pcm_ring(format, 2).unwrap();
        tx.try_push(&[0.5]).unwrap();
        drop(tx);
        assert!(!rx.producer_open());
        let mut frames = [9.; 2];
        assert_eq!(
            rx.read_into(&mut frames).unwrap(),
            PullReport {
                read_frames: 1,
                silence_frames: 1
            }
        );
        assert_eq!(frames, [0.5, 0.0]);
    }

    #[test]
    fn producer_and_consumer_exchange_complete_interleaved_frames_on_two_threads() {
        let (mut tx, mut rx) = pcm_ring(PcmFormat::new(48_000, 2).unwrap(), 3).unwrap();
        let producer = std::thread::spawn(move || {
            for i in 1..=512 {
                while tx
                    .try_push(&[i as f32, -(i as f32)])
                    .unwrap()
                    .written_frames
                    == 0
                {
                    std::thread::yield_now();
                }
            }
        });
        let mut seen = 0;
        while seen < 512 {
            let mut frame = [0.; 2];
            if rx.read_into(&mut frame).unwrap().read_frames != 0 {
                seen += 1;
                assert_eq!(frame, [seen as f32, -(seen as f32)]);
            } else {
                assert!(rx.producer_open() || rx.available_frames() > 0);
                std::thread::yield_now();
            }
        }
        producer.join().unwrap();
    }
    #[test]
    fn diagnostics_only_count_transport_added_silence_while_connected() {
        let fmt = PcmFormat::new(44_100, 2).unwrap();
        let (mut tx, mut rx) = pcm_ring(fmt, 3).unwrap();
        let diag = tx.diagnostics();
        tx.try_push(&[0.0, -0.0, 0.0, 0.0]).unwrap();
        let mut output = [0.0; 8];
        let report = rx.read_into(&mut output).unwrap();
        assert_eq!((report.read_frames, report.silence_frames), (2, 2));
        assert_eq!(diag.underrun_frames(), 2);

        tx.try_push(&[0.0, 0.0]).unwrap();
        let report = rx.read_into(&mut output[..2]).unwrap();
        assert_eq!(report.silence_frames, 0);
        assert_eq!(diag.underrun_frames(), 2);

        drop(tx);
        assert_eq!(rx.read_into(&mut output).unwrap().silence_frames, 4);
        assert_eq!(diag.underrun_frames(), 2);
    }
}
