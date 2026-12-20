//! Device-free compressed-audio decoding. Windows uses the software Media
//! Foundation decoder; every other platform uses the pure-Rust decoders in
//! `audio_decode`. This accepts original compressed frames and returns real
//! interleaved Float32 PCM. No render endpoint, resampler, network, guest
//! pointer or audio file is used.
use crate::audio_output::PcmFormat;
use std::fmt;

const MAX_PACKET_BYTES: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp3DecodeError {
    UnsupportedPlatform,
    UnsupportedFormat,
    InvalidPacket,
    Ended,
    Busy,
    WorkerLost,
    Timeout,
    OutputLimit,
    Native {
        operation: &'static str,
        hresult: i32,
    },
}

impl fmt::Display for Mp3DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Native { operation, hresult } => {
                write!(f, "{operation}: HRESULT {:#010x}", *hresult as u32)
            }
            Self::UnsupportedPlatform => {
                write!(f, "a software MP3 decoder is unavailable on this platform")
            }
            Self::UnsupportedFormat => {
                write!(f, "unsupported MP3 rate, channel layout, or decoded format")
            }
            Self::InvalidPacket => write!(
                f,
                "expected one complete MP3 frame matching the configured stream"
            ),
            Self::Ended => write!(
                f,
                "MP3 stream ended; reset the decoder before submitting more packets"
            ),
            Self::Busy => write!(f, "MP3 decoder resource limit reached"),
            Self::WorkerLost => write!(f, "MP3 decoder worker stopped"),
            Self::Timeout => write!(f, "MP3 decoder did not respond before the deadline"),
            Self::OutputLimit => write!(f, "MP3 decoder output exceeded the bounded operation"),
        }
    }
}
impl std::error::Error for Mp3DecodeError {}

pub struct Mp3Decoder {
    format: PcmFormat,
    #[cfg(windows)]
    worker: win::Worker,
    #[cfg(not(windows))]
    native: crate::audio_decode::Decoder,
}

impl Mp3Decoder {
    pub fn new(format: PcmFormat) -> Result<Self, Mp3DecodeError> {
        #[cfg(windows)]
        {
            if !matches!(
                format.sample_rate(),
                8000 | 11025 | 12000 | 16000 | 22050 | 24000 | 32000 | 44100 | 48000
            ) {
                return Err(Mp3DecodeError::UnsupportedFormat);
            }
            Ok(Self {
                format,
                worker: win::Worker::new(format)?,
            })
        }
        #[cfg(not(windows))]
        {
            // Rate and channel acceptance is decided per decoded frame here,
            // because the container is unknown until the first packet.
            Ok(Self {
                format,
                native: crate::audio_decode::Decoder::new(format)?,
            })
        }
    }

    pub fn format(&self) -> PcmFormat {
        self.format
    }

    /// Submit one MPEG Layer III frame. Empty output means the decoder has
    /// accepted the input but needs more data to produce PCM.
    pub fn push_packet(&mut self, packet: &[u8]) -> Result<Vec<f32>, Mp3DecodeError> {
        #[cfg(windows)]
        {
            let frames = packet_frames(packet, self.format)?;
            self.worker.push(packet, frames)
        }
        #[cfg(not(windows))]
        {
            self.native.push(packet)
        }
    }

    pub fn finish(&mut self) -> Result<Vec<f32>, Mp3DecodeError> {
        #[cfg(windows)]
        {
            self.worker.finish()
        }
        #[cfg(not(windows))]
        {
            self.native.finish()
        }
    }

    pub fn reset(&mut self) -> Result<(), Mp3DecodeError> {
        #[cfg(windows)]
        {
            self.worker.reset()
        }
        #[cfg(not(windows))]
        {
            self.native.reset()
        }
    }
}

/// Validate structural frame size and format before handing bytes to the codec.
/// Free-bitrate and rate/channel changes within a stream are not supported.
pub(crate) fn packet_frames(bytes: &[u8], format: PcmFormat) -> Result<u32, Mp3DecodeError> {
    if !(4..=MAX_PACKET_BYTES).contains(&bytes.len()) || bytes[0] != 0xff || bytes[1] & 0xe6 != 0xe2
    {
        return Err(Mp3DecodeError::InvalidPacket);
    }
    let version = (bytes[1] >> 3) & 3;
    let rate_index = usize::from((bytes[2] >> 2) & 3);
    let bitrate_index = usize::from(bytes[2] >> 4);
    let (divisor, bitrate_table, frames) = match version {
        3 => (
            1,
            [
                0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
            ],
            1152,
        ),
        2 => (
            2,
            [
                0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
            ],
            576,
        ),
        0 => (
            4,
            [
                0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
            ],
            576,
        ),
        _ => return Err(Mp3DecodeError::InvalidPacket),
    };
    let rate = [44100, 48000, 32000]
        .get(rate_index)
        .ok_or(Mp3DecodeError::InvalidPacket)?
        / divisor;
    let bitrate = bitrate_table[bitrate_index] * 1000;
    let channels = if bytes[3] >> 6 == 3 { 1 } else { 2 };
    let expected = frames / 8 * bitrate / rate + u32::from((bytes[2] >> 1) & 1);
    if bitrate == 0
        || expected as usize != bytes.len()
        || rate != format.sample_rate()
        || channels != format.channels()
    {
        return Err(Mp3DecodeError::InvalidPacket);
    }
    Ok(frames)
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::{
        mem::ManuallyDrop,
        slice,
        sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };
    use windows::core::{Error, IUnknown};
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };

    type PcmResult = Result<Vec<f32>, Mp3DecodeError>;
    const DEADLINE: Duration = Duration::from_secs(8);
    const MAX_OUTPUT_BYTES: usize = 256 * 1024;
    const MAX_INSTANCES: usize = 16;
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);

    enum Work {
        Packet(Vec<u8>, u32, mpsc::SyncSender<PcmResult>),
        Finish(mpsc::SyncSender<PcmResult>),
        Reset(mpsc::SyncSender<Result<(), Mp3DecodeError>>),
    }

    trait Backend {
        fn packet(&mut self, bytes: &[u8], frames: u32) -> PcmResult;
        fn finish(&mut self) -> PcmResult;
        fn reset(&mut self) -> Result<(), Mp3DecodeError>;
    }
    pub(super) struct Worker {
        send: Option<mpsc::SyncSender<Work>>,
    }

    struct Permit;
    impl Permit {
        fn acquire() -> Result<Self, Mp3DecodeError> {
            let mut observed = ACTIVE.load(Ordering::Relaxed);
            while observed < MAX_INSTANCES {
                match ACTIVE.compare_exchange_weak(
                    observed,
                    observed + 1,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return Ok(Self),
                    Err(next) => observed = next,
                }
            }
            Err(Mp3DecodeError::Busy)
        }
    }
    impl Drop for Permit {
        fn drop(&mut self) {
            ACTIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }

    impl Worker {
        pub(super) fn new(format: PcmFormat) -> Result<Self, Mp3DecodeError> {
            Self::start(move || Decoder::new(format))
        }

        fn start<B: Backend + 'static>(
            open: impl FnOnce() -> Result<B, Mp3DecodeError> + Send + 'static,
        ) -> Result<Self, Mp3DecodeError> {
            let permit = Permit::acquire()?;
            let (send, receive) = mpsc::sync_channel(1);
            let (ready, opened) = mpsc::sync_channel(1);
            thread::Builder::new()
                .name("wineglass-mp3-decoder".into())
                .spawn(move || {
                    let _permit = permit;
                    let mut backend = match open() {
                        Ok(b) => b,
                        Err(e) => {
                            let _ = ready.send(Err(e));
                            return;
                        }
                    };
                    if ready.send(Ok(())).is_err() {
                        return;
                    }
                    while let Ok(work) = receive.recv() {
                        match work {
                            Work::Packet(bytes, frames, answer) => {
                                let _ = answer.send(backend.packet(&bytes, frames));
                            }
                            Work::Finish(answer) => {
                                let _ = answer.send(backend.finish());
                            }
                            Work::Reset(answer) => {
                                let _ = answer.send(backend.reset());
                            }
                        }
                    }
                })
                .map_err(|_| Mp3DecodeError::WorkerLost)?;
            opened.recv_timeout(DEADLINE).map_err(channel_error)??;
            Ok(Self { send: Some(send) })
        }

        fn request<T>(
            &mut self,
            make: impl FnOnce(mpsc::SyncSender<Result<T, Mp3DecodeError>>) -> Work,
        ) -> Result<T, Mp3DecodeError> {
            let (answer, response) = mpsc::sync_channel(1);
            self.send
                .as_ref()
                .ok_or(Mp3DecodeError::WorkerLost)?
                .try_send(make(answer))
                .map_err(|_| Mp3DecodeError::WorkerLost)?;
            match response.recv_timeout(DEADLINE) {
                Ok(result) => result,
                Err(err) => {
                    self.send = None;
                    Err(channel_error(err))
                }
            }
        }

        pub(super) fn push(&mut self, bytes: &[u8], frames: u32) -> PcmResult {
            self.request(|answer| Work::Packet(bytes.to_vec(), frames, answer))
        }
        pub(super) fn finish(&mut self) -> PcmResult {
            self.request(Work::Finish)
        }
        pub(super) fn reset(&mut self) -> Result<(), Mp3DecodeError> {
            self.request(Work::Reset)
        }
    }

    fn channel_error(e: mpsc::RecvTimeoutError) -> Mp3DecodeError {
        match e {
            mpsc::RecvTimeoutError::Disconnected => Mp3DecodeError::WorkerLost,
            mpsc::RecvTimeoutError::Timeout => Mp3DecodeError::Timeout,
        }
    }

    fn failure(operation: &'static str, error: Error) -> Mp3DecodeError {
        Mp3DecodeError::Native {
            operation,
            hresult: error.code().0,
        }
    }

    struct Platform {
        mf: bool,
    }
    impl Platform {
        fn new() -> Result<Self, Mp3DecodeError> {
            // SAFETY: this private worker thread owns its COM and MF lifetime.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .map_err(|e| failure("CoInitializeEx", e))?;
            let mut p = Self { mf: false };
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }
                .map_err(|e| failure("MFStartup", e))?;
            p.mf = true;
            Ok(p)
        }
    }
    impl Drop for Platform {
        fn drop(&mut self) {
            // SAFETY: all transform interfaces drop first; this is their owning thread.
            unsafe {
                if self.mf {
                    let _ = MFShutdown();
                }
                CoUninitialize();
            }
        }
    }

    struct Decoder {
        transform: IMFTransform,
        _platform: Platform,
        format: PcmFormat,
        submitted_frames: u64,
        ended: bool,
    }

    impl Decoder {
        fn new(format: PcmFormat) -> Result<Self, Mp3DecodeError> {
            let platform = Platform::new()?;
            let d = || -> windows::core::Result<IMFTransform> {
                // SAFETY: CLSID names the in-process Microsoft software MP3 decoder.
                unsafe {
                    let transform: IMFTransform = CoCreateInstance(
                        &CLSID_MP3DecMediaObject,
                        None::<&IUnknown>,
                        CLSCTX_INPROC_SERVER,
                    )?;
                    let input = MFCreateMediaType()?;
                    input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                    input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_MP3)?;
                    input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(format.channels()))?;
                    input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, format.sample_rate())?;
                    transform.SetInputType(0, &input, 0)?;

                    let output = MFCreateMediaType()?;
                    let channels = u32::from(format.channels());
                    output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                    output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                    output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
                    output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, format.sample_rate())?;
                    output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                    output.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2)?;
                    output.SetUINT32(
                        &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                        format.sample_rate() * channels * 2,
                    )?;
                    transform.SetOutputType(0, &output, 0)?;
                    transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                    transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                    Ok(transform)
                }
            };
            let transform = d().map_err(|e| failure("MP3 decoder format negotiation", e))?;
            Ok(Self {
                transform,
                _platform: platform,
                format,
                submitted_frames: 0,
                ended: false,
            })
        }

        fn make_input(&self, bytes: &[u8], frames: u32) -> Result<IMFSample, Mp3DecodeError> {
            let t0 = self.submitted_frames.saturating_mul(10_000_000)
                / u64::from(self.format.sample_rate());
            let t1 = self
                .submitted_frames
                .saturating_add(u64::from(frames))
                .saturating_mul(10_000_000)
                / u64::from(self.format.sample_rate());
            let make = || -> windows::core::Result<IMFSample> {
                // SAFETY: bytes are bounded and look like one complete MP3 frame.
                unsafe {
                    let sample = MFCreateSample()?;
                    let buffer = MFCreateMemoryBuffer(bytes.len() as u32)?;
                    let mut dst = std::ptr::null_mut();
                    buffer.Lock(&mut dst, None, None)?;
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
                    buffer.Unlock()?;
                    buffer.SetCurrentLength(bytes.len() as u32)?;
                    sample.AddBuffer(&buffer)?;
                    sample.SetSampleTime(t0 as i64)?;
                    sample.SetSampleDuration((t1 - t0) as i64)?;
                    Ok(sample)
                }
            };
            make().map_err(|e| failure("creating compressed MP3 sample", e))
        }

        fn drain(&mut self, pcm: &mut Vec<f32>) -> Result<(), Mp3DecodeError> {
            // SAFETY: all interfaces are owned by this worker; stream ID zero is
            // the decoder's one documented input/output pair.
            let info = unsafe { self.transform.GetOutputStreamInfo(0) }
                .map_err(|e| failure("GetOutputStreamInfo", e))?;
            for _ in 0..32 {
                let provides = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
                let sample = if provides {
                    None
                } else {
                    let capacity = (info.cbSize as usize).max(8192);
                    if capacity > MAX_OUTPUT_BYTES {
                        return Err(Mp3DecodeError::OutputLimit);
                    }
                    let make = || -> windows::core::Result<IMFSample> {
                        // SAFETY: we allocate a writable native sample of the requested size.
                        unsafe {
                            let s = MFCreateSample()?;
                            let b = if info.cbAlignment > 1 {
                                MFCreateAlignedMemoryBuffer(capacity as u32, info.cbAlignment - 1)?
                            } else {
                                MFCreateMemoryBuffer(capacity as u32)?
                            };
                            s.AddBuffer(&b)?;
                            Ok(s)
                        }
                    };
                    Some(make().map_err(|e| failure("allocating decoded PCM sample", e))?)
                };
                let mut slot = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(sample),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0;
                // SAFETY: slot has exactly the one negotiated stream and managed owners.
                let result = unsafe { self.transform.ProcessOutput(0, &mut slot, &mut status) };
                let [slot] = slot;
                drop(ManuallyDrop::into_inner(slot.pEvents));
                let sample = ManuallyDrop::into_inner(slot.pSample);
                match result {
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(failure("decoding MP3", e)),
                    Ok(()) => {}
                }
                if let Some(sample) = sample {
                    self.append_pcm(&sample, pcm)?;
                }
            }
            Err(Mp3DecodeError::OutputLimit)
        }

        fn append_pcm(&self, sample: &IMFSample, pcm: &mut Vec<f32>) -> Result<(), Mp3DecodeError> {
            // SAFETY: the decoder returned an owned native sample, not a guest pointer.
            let b = unsafe { sample.ConvertToContiguousBuffer() }
                .map_err(|e| failure("reading decoded PCM", e))?;
            let mut data = std::ptr::null_mut();
            let mut len = 0;
            unsafe { b.Lock(&mut data, None, Some(&mut len)) }
                .map_err(|e| failure("locking decoded PCM", e))?;
            let len = len as usize;
            let block = usize::from(self.format.channels()) * 2;
            let result = match len {
                0 => Ok(()),
                n if n > MAX_OUTPUT_BYTES.saturating_sub(pcm.len() * 2) => {
                    Err(Mp3DecodeError::OutputLimit)
                }
                n if data.is_null() || n % block != 0 => Err(Mp3DecodeError::UnsupportedFormat),
                _ => {
                    // SAFETY: successful Lock exposes exactly len initialized bytes until Unlock.
                    pcm.extend(
                        unsafe { slice::from_raw_parts(data, len) }
                            .chunks_exact(2)
                            .map(|w| f32::from(i16::from_le_bytes([w[0], w[1]])) / 32768.0),
                    );
                    Ok(())
                }
            };
            let unlock = unsafe { b.Unlock() }.map_err(|e| failure("unlocking decoded PCM", e));
            result.and(unlock)
        }
    }

    impl Backend for Decoder {
        fn packet(&mut self, bytes: &[u8], frames: u32) -> PcmResult {
            if self.ended {
                return Err(Mp3DecodeError::Ended);
            }
            let sample = self.make_input(bytes, frames)?;
            let mut pcm = Vec::new();
            // SAFETY: the sample's native storage was populated by make_input.
            let mut result = unsafe { self.transform.ProcessInput(0, &sample, 0) };
            if result
                .as_ref()
                .is_err_and(|e| e.code() == MF_E_NOTACCEPTING)
            {
                self.drain(&mut pcm)?;
                result = unsafe { self.transform.ProcessInput(0, &sample, 0) };
            }
            result.map_err(|e| failure("feeding compressed MP3", e))?;
            self.submitted_frames = self.submitted_frames.saturating_add(u64::from(frames));
            self.drain(&mut pcm)?;
            Ok(pcm)
        }

        fn finish(&mut self) -> PcmResult {
            if self.ended {
                return Ok(Vec::new());
            }
            self.ended = true;
            // SAFETY: the decoder owns stream zero and remains on its COM thread.
            unsafe {
                self.transform
                    .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0)
                    .and_then(|_| self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0))
            }
            .map_err(|e| failure("draining the MP3 decoder", e))?;
            let mut pcm = Vec::new();
            self.drain(&mut pcm)?;
            Ok(pcm)
        }

        fn reset(&mut self) -> Result<(), Mp3DecodeError> {
            // SAFETY: the decoder owns stream zero and remains on its COM thread.
            unsafe {
                self.transform
                    .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)
                    .and_then(|_| {
                        self.transform
                            .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                    })
            }
            .map_err(|e| failure("resetting the MP3 decoder", e))?;
            self.submitted_frames = 0;
            self.ended = false;
            Ok(())
        }
    }

    #[cfg(test)]
    #[test]
    fn worker_relays_packet_eos_and_reset_without_opening_a_device() {
        struct Fake(u32);
        impl Backend for Fake {
            fn packet(&mut self, bytes: &[u8], frames: u32) -> PcmResult {
                assert_eq!(bytes, [1, 2, 3]);
                self.0 += frames;
                Ok(vec![0.25, -0.5])
            }
            fn finish(&mut self) -> PcmResult {
                Ok(vec![self.0 as f32])
            }
            fn reset(&mut self) -> Result<(), Mp3DecodeError> {
                self.0 = 0;
                Ok(())
            }
        }
        let mut worker = Worker::start(|| Ok(Fake(0))).unwrap();
        assert_eq!(worker.push(&[1, 2, 3], 12).unwrap(), [0.25, -0.5]);
        assert_eq!(worker.finish().unwrap(), [12.0]);
        worker.reset().unwrap();
        assert_eq!(worker.finish().unwrap(), [0.0]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Original MPEG-1 Layer III fixture: stereo, 44.1 kHz, 128 kbps, no CRC,
    /// one positive Huffman-table-1 coefficient in the first granule.
    fn synthetic_frame() -> Vec<u8> {
        fn put(dst: &mut [u8], bit: &mut usize, width: usize, value: u32) {
            for i in (0..width).rev() {
                dst[*bit / 8] |= (((value >> i) & 1) as u8) << (7 - *bit % 8);
                *bit += 1;
            }
        }
        let mut frame = vec![0u8; 417];
        frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        let mut bit = 32;
        put(&mut frame, &mut bit, 9 + 3 + 8, 0);
        for channel_granule in 0..4 {
            let tone = u32::from(channel_granule == 0);
            for (width, value) in [
                (12, tone * 3),
                (9, tone),
                (8, 210),
                (4, 0),
                (1, 0),
                (5, tone),
                (5, 0),
                (5, 0),
                (4, 0),
                (3, 0),
                (1, 0),
                (1, 0),
                (1, 0),
            ] {
                put(&mut frame, &mut bit, width, value);
            }
        }
        assert_eq!(bit, 288);
        put(&mut frame, &mut bit, 3, 0b010);
        frame
    }

    /// The same authored frame through the pure-Rust path: proves the Android
    /// decoder produces real signal without a device or an audio asset.
    #[cfg(not(windows))]
    #[test]
    fn software_decodes_authored_mp3_to_nonzero_pcm_without_device() {
        let config = PcmFormat::new(44_100, 2).unwrap();
        let packet = synthetic_frame();
        let mut decoder = Mp3Decoder::new(config).unwrap();
        assert_eq!(decoder.format(), config);
        assert!(decoder.push_packet(&[0; 8]).is_err());
        let mut samples = Vec::new();
        for _ in 0..8 {
            samples.extend(decoder.push_packet(&packet).unwrap());
        }
        samples.extend(decoder.finish().unwrap());
        assert_eq!(samples.len() % 2, 0);
        assert!(samples.len() >= 1152 * 2);
        assert!(samples
            .iter()
            .all(|x| x.is_finite() && (-1.0..=1.0).contains(x)));
        assert!(
            samples.iter().any(|&x| x != 0.0),
            "real decoder returned no signal"
        );
        assert!(decoder.push_packet(&packet).is_err());
        decoder.reset().unwrap();
        decoder.push_packet(&packet).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_decodes_authored_mp3_to_nonzero_pcm_without_device() {
        let config = PcmFormat::new(44_100, 2).unwrap();
        let packet = synthetic_frame();
        let mut decoder = Mp3Decoder::new(config).unwrap();
        assert_eq!(decoder.format(), config);
        assert!(decoder.push_packet(&[0; 8]).is_err());
        let mut samples = Vec::new();
        for _ in 0..8 {
            samples.extend(decoder.push_packet(&packet).unwrap());
        }
        samples.extend(decoder.finish().unwrap());
        assert_eq!(samples.len() % 2, 0);
        assert!(samples.len() >= 1152 * 2);
        assert!(samples
            .iter()
            .all(|x| x.is_finite() && (-1.0..=1.0).contains(x)));
        assert!(
            samples.iter().any(|&x| x != 0.0),
            "real decoder returned no signal"
        );
        assert!(decoder.push_packet(&packet).is_err());
        decoder.reset().unwrap();
        decoder.push_packet(&packet).unwrap();
    }
}
