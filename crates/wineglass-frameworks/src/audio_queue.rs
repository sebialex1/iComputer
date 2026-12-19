//! Device-free AudioQueue state for sequential, offline MPEG Layer III decoding.
//!
//! The Machine owns guest callback execution; the decoder owns compressed
//! state. The queue exchanges owned packets, actual decoded samples and refill
//! arguments with those two components, without invoking either under a lock.
//! References: Apple's AudioQueueBuffer, AudioQueueEnqueueBuffer,
//! AudioQueueSetOfflineRenderFormat, and Core Audio Essentials.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use wineglass_host::audio_output::PcmFormat;
use wineglass_runtime::GuestMemory;

type Status = i32;
const UNSUPPORTED_FORMAT: Status = i32::from_be_bytes(*b"fmt?");
const INVALID_BUFFER: Status = -66687;
const BUFFER_EMPTY: Status = -66686;
const INVALID_PROPERTY_SIZE: Status = -66683;
const INVALID_PROPERTY_VALUE: Status = -66675;
const INVALID_PARAMETER: Status = -66682;
const BUFFER_IN_QUEUE: Status = -66679;
const INVALID_RUN_STATE: Status = -66678;
const INVALID_OFFLINE_MODE: Status = -66668;
const MEMORY_FULL: Status = -108;
const BUFFER_WIRE_BYTES: u64 = 56;
const DESCRIPTOR_BYTES: u64 = 16;
const MAX_QUEUES: usize = 8;
const MAX_BUFFERS: usize = 16;
const MAX_BUFFER_BYTES: u32 = 2 * 1024 * 1024;
const MAX_GUEST_BUFFER_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PACKETS: u32 = 4096;
const MAX_PACKET_BYTES: usize = 16 * 1024;
const MAX_READY_FRAMES: usize = 65_536;
const MAX_DECODE_BATCH_FRAMES: usize = 8_192;
const MAX_RENDER_FRAMES: u32 = 32_768;
// AudioTimeStamp represents sample positions as f64, exact to this frame.
const MAX_EXACT_SAMPLE_TIME: u64 = 1 << 53;

#[derive(Clone, Copy)]
struct Asbd {
    rate: f64,
    format: u32,
    flags: u32,
    packet_bytes: u32,
    packet_frames: u32,
    frame_bytes: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

impl Asbd {
    fn read(mem: &GuestMemory, addr: u64) -> Result<Self, Status> {
        if addr == 0 {
            return Err(INVALID_PARAMETER);
        }
        let data = mem.read_bytes(addr, 40).map_err(|_| INVALID_PARAMETER)?;
        Ok(Self {
            rate: f64::from_bits(u64_at(&data, 0)),
            format: u32_at(&data, 8),
            flags: u32_at(&data, 12),
            packet_bytes: u32_at(&data, 16),
            packet_frames: u32_at(&data, 20),
            frame_bytes: u32_at(&data, 24),
            channels: u32_at(&data, 28),
            bits: u32_at(&data, 32),
            reserved: u32_at(&data, 36),
        })
    }

    fn pcm(self) -> Result<PcmFormat, Status> {
        if self.reserved != 0
            || !self.rate.is_finite()
            || self.rate.fract() != 0.0
            || !(8_000.0..=192_000.0).contains(&self.rate)
        {
            return Err(UNSUPPORTED_FORMAT);
        }
        let channels = u16::try_from(self.channels).map_err(|_| UNSUPPORTED_FORMAT)?;
        PcmFormat::new(self.rate as u32, channels).map_err(|_| UNSUPPORTED_FORMAT)
    }

    fn mp3(self) -> Result<PcmFormat, Status> {
        let format = self.pcm()?;
        if self.format != u32::from_be_bytes(*b".mp3")
            || self.flags != 0
            || self.bits != 0
            || self.frame_bytes != 0
            || self.packet_bytes as usize > MAX_PACKET_BYTES
            || !matches!(self.packet_frames, 0 | 576 | 1152)
            || !matches!(
                format.sample_rate(),
                8000 | 11025 | 12000 | 16000 | 22050 | 24000 | 32000 | 44100 | 48000
            )
        {
            return Err(UNSUPPORTED_FORMAT);
        }
        Ok(format)
    }

    fn output(self, expected: PcmFormat) -> Result<Sample, Status> {
        if self.pcm()? != expected
            || self.format != u32::from_be_bytes(*b"lpcm")
            || self.packet_frames != 1
        {
            return Err(UNSUPPORTED_FORMAT);
        }
        // IsNonMixable is immaterial for this device-free output.
        let sample = match (self.flags & !(1 << 6), self.bits) {
            (0x09, 32) => Sample::F32, // float + packed
            (0x0c, 16) => Sample::I16, // signed integer + packed
            _ => return Err(UNSUPPORTED_FORMAT),
        };
        let stride = sample.bytes() as u32 * self.channels;
        if self.packet_bytes != stride || self.frame_bytes != stride {
            return Err(UNSUPPORTED_FORMAT);
        }
        Ok(sample)
    }
}

fn read_canonical_layout(mem: &GuestMemory, addr: u64, channels: u16) -> Result<u32, Status> {
    if addr == 0 {
        return Err(INVALID_PARAMETER);
    }
    let layout = mem.read_bytes(addr, 12).map_err(|_| INVALID_PARAMETER)?;
    let expected = match channels {
        1 => (100 << 16) | 1, // kAudioChannelLayoutTag_Mono
        2 => (101 << 16) | 2, // kAudioChannelLayoutTag_Stereo
        _ => return Err(INVALID_PROPERTY_VALUE),
    };
    // These tags define channel order directly; no bitmap or per-channel
    // descriptions are needed. Do not silently reinterpret other orders.
    if u32_at(&layout, 0) != expected || u32_at(&layout, 8) != 0 {
        return Err(INVALID_PROPERTY_VALUE);
    }
    Ok(expected)
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn u64_at(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

#[derive(Clone, Copy)]
enum Sample {
    F32,
    I16,
}

impl Sample {
    fn bytes(self) -> usize {
        match self {
            Self::F32 => 4,
            Self::I16 => 2,
        }
    }

    fn append(self, value: f32, bytes: &mut Vec<u8>) {
        match self {
            Self::F32 => bytes.extend_from_slice(&value.to_le_bytes()),
            Self::I16 => {
                let sample = (value.clamp(-1.0, 1.0) * 32768.0).round() as i16;
                bytes.extend_from_slice(&sample.to_le_bytes());
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Buffer {
    data: u64,
    capacity: u32,
    desc_ptr: u64,
    desc_capacity: u32,
    allocation: u64,
    queued: bool,
}

impl Buffer {
    fn wire(self, mem: &GuestMemory, addr: u64) -> Result<(u32, u32), Status> {
        let data = mem
            .read_bytes(addr, BUFFER_WIRE_BYTES as usize)
            .map_err(|_| INVALID_BUFFER)?;
        if u32_at(&data, 0) != self.capacity
            || u64_at(&data, 8) != self.data
            || u32_at(&data, 32) != self.desc_capacity
            || u64_at(&data, 40) != self.desc_ptr
        {
            return Err(INVALID_BUFFER);
        }
        Ok((u32_at(&data, 16), u32_at(&data, 48)))
    }
}

struct Entry {
    buffer: u64,
    audio: Vec<u8>,
    packets: Vec<Range<usize>>,
    next: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Open,
    Requested,
    Drained,
}

struct Queue {
    pcm: PcmFormat,
    fixed_packet_bytes: usize,
    mp3_packet_frames: u32,
    callback: u64,
    user: u64,
    source_layout: Option<u32>,
    output: Option<Sample>,
    running: bool,
    position: Option<u64>,
    buffers: BTreeMap<u64, Buffer>,
    packets: VecDeque<Entry>,
    ready: VecDeque<f32>,
    // One in-flight decoder call per queue. The ticket is process-unique even
    // after stop/dispose, so stale completions cannot modify a re-used handle.
    pending: Option<(u64, bool)>,
    end: End,
    failure: Option<Status>,
}

impl Queue {
    fn usable(&self) -> Result<(), Status> {
        self.failure.map_or(Ok(()), Err)
    }

    fn ready_frames(&self) -> usize {
        self.ready.len() / usize::from(self.pcm.channels())
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) struct Refill {
    pub function: u64,
    pub args: [u64; 3],
}

pub(super) struct DecodeWork {
    pub ticket: u64,
    /// Some: send this complete MP3 packet to the decoder. None: request the
    /// decoder's real finish operation and return any delayed PCM.
    pub bytes: Option<Vec<u8>>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Render {
    /// Actual frames written (a short/zero result only after decoder drain).
    Frames(u32),
    /// Nothing was consumed or written. Decode/refill and retry at this time.
    NeedInput,
}

#[derive(Default)]
pub(super) struct AudioQueues {
    queues: BTreeMap<u64, Queue>,
    allocation: u64,
    ticket: u64,
}

impl AudioQueues {
    fn queue(&self, id: u64) -> Result<&Queue, Status> {
        self.queues.get(&id).ok_or(INVALID_PARAMETER)
    }

    fn queue_mut(&mut self, id: u64) -> Result<&mut Queue, Status> {
        self.queues.get_mut(&id).ok_or(INVALID_PARAMETER)
    }

    /// The caller validates run-loop/flag support and the guest out pointer.
    /// On success the caller must create a matching decoder before starting.
    pub fn new_output(
        &mut self,
        mem: &mut GuestMemory,
        asbd: u64,
        callback: u64,
        user: u64,
    ) -> Result<u64, Status> {
        let asbd = Asbd::read(mem, asbd)?;
        let pcm = asbd.mp3()?;
        if callback == 0 || callback % 4 != 0 || !mem.is_mapped(callback, 4) {
            return Err(INVALID_PARAMETER);
        }
        if self.queues.len() >= MAX_QUEUES {
            return Err(MEMORY_FULL);
        }
        let id = mem.allocate_scratch(1).ok_or(MEMORY_FULL)?;
        self.queues.insert(
            id,
            Queue {
                pcm,
                fixed_packet_bytes: asbd.packet_bytes as usize,
                mp3_packet_frames: asbd.packet_frames,
                callback,
                user,
                source_layout: None,
                output: None,
                running: false,
                position: None,
                buffers: BTreeMap::new(),
                packets: VecDeque::new(),
                ready: VecDeque::new(),
                pending: None,
                end: End::Open,
                failure: None,
            },
        );
        Ok(id)
    }

    pub fn format(&self, id: u64) -> Result<PcmFormat, Status> {
        Ok(self.queue(id)?.pcm)
    }

    pub fn allocate_buffer(
        &mut self,
        mem: &mut GuestMemory,
        id: u64,
        capacity: u32,
        desc_capacity: u32,
    ) -> Result<u64, Status> {
        if !(1..=MAX_BUFFER_BYTES).contains(&capacity) || desc_capacity > MAX_PACKETS {
            return Err(INVALID_PARAMETER);
        }
        let padded = (u64::from(capacity) + 7) & !7;
        let size = BUFFER_WIRE_BYTES + padded + u64::from(desc_capacity) * DESCRIPTOR_BYTES;
        if self.allocation + size > MAX_GUEST_BUFFER_BYTES
            || self.queue(id)?.buffers.len() >= MAX_BUFFERS
        {
            return Err(MEMORY_FULL);
        }
        let addr = mem.allocate_scratch(size).ok_or(MEMORY_FULL)?;
        let data = addr + BUFFER_WIRE_BYTES;
        let desc_ptr = if desc_capacity == 0 { 0 } else { data + padded };
        let mut abi = [0; BUFFER_WIRE_BYTES as usize];
        abi[0..4].copy_from_slice(&capacity.to_le_bytes());
        abi[8..16].copy_from_slice(&data.to_le_bytes());
        abi[32..36].copy_from_slice(&desc_capacity.to_le_bytes());
        abi[40..48].copy_from_slice(&desc_ptr.to_le_bytes());
        if mem.write_bytes(addr, &abi).is_err() {
            mem.release_scratch(addr);
            return Err(INVALID_BUFFER);
        }
        self.queue_mut(id)?.buffers.insert(
            addr,
            Buffer {
                data,
                capacity,
                desc_ptr,
                desc_capacity,
                allocation: size,
                queued: false,
            },
        );
        self.allocation += size;
        Ok(addr)
    }

    pub fn free_buffer(&mut self, mem: &mut GuestMemory, id: u64, buf: u64) -> Result<(), Status> {
        let queue = self.queue_mut(id)?;
        let buffer = queue.buffers.get(&buf).ok_or(INVALID_BUFFER)?;
        if buffer.queued {
            return Err(BUFFER_IN_QUEUE);
        }
        let size = buffer.allocation;
        queue.buffers.remove(&buf);
        self.allocation -= size;
        mem.release_scratch(buf);
        Ok(())
    }

    pub fn enqueue(
        &mut self,
        mem: &GuestMemory,
        id: u64,
        addr: u64,
        desc_count: u32,
        desc_ptr: u64,
    ) -> Result<(), Status> {
        let q = self.queue_mut(id)?;
        q.usable()?;
        if q.end != End::Open {
            return Err(INVALID_RUN_STATE);
        }
        let buf = q.buffers.get_mut(&addr).ok_or(INVALID_BUFFER)?;
        if buf.queued {
            return Err(BUFFER_IN_QUEUE);
        }
        let (bytes, internal_count) = buf.wire(mem, addr)?;
        if bytes == 0 {
            return Err(BUFFER_EMPTY);
        }
        if bytes > buf.capacity {
            return Err(INVALID_BUFFER);
        }
        let (count, ptr) = if buf.desc_capacity != 0 {
            if desc_count != 0 || desc_ptr != 0 || internal_count > buf.desc_capacity {
                return Err(INVALID_PARAMETER);
            }
            (internal_count, buf.desc_ptr)
        } else {
            (desc_count, desc_ptr)
        };
        let mut packet_ranges = Vec::new();
        if count == 0 {
            if (buf.desc_capacity == 0 && ptr != 0)
                || q.fixed_packet_bytes == 0
                || bytes as usize % q.fixed_packet_bytes != 0
                || bytes as usize / q.fixed_packet_bytes > MAX_PACKETS as usize
            {
                return Err(INVALID_PARAMETER);
            }
            packet_ranges.extend(
                (0..bytes as usize)
                    .step_by(q.fixed_packet_bytes)
                    .map(|from| from..from + q.fixed_packet_bytes),
            );
        } else {
            if count > MAX_PACKETS || ptr == 0 {
                return Err(INVALID_PARAMETER);
            }
            let desc = mem
                .read_bytes(ptr, (u64::from(count) * DESCRIPTOR_BYTES) as usize)
                .map_err(|_| INVALID_PARAMETER)?;
            let mut last_end = 0;
            for d in desc.chunks_exact(DESCRIPTOR_BYTES as usize) {
                let from = usize::try_from(u64_at(d, 0) as i64).map_err(|_| INVALID_PARAMETER)?;
                let packet_frames = u32_at(d, 8);
                let len = u32_at(d, 12) as usize;
                if from < last_end
                    || len == 0
                    || len > MAX_PACKET_BYTES
                    || !matches!(packet_frames, 0 | 576 | 1152)
                    || (packet_frames != 0
                        && q.mp3_packet_frames != 0
                        && packet_frames != q.mp3_packet_frames)
                    || (q.fixed_packet_bytes != 0 && len != q.fixed_packet_bytes)
                {
                    return Err(INVALID_PARAMETER);
                }
                let end = from
                    .checked_add(len)
                    .filter(|&end| end <= bytes as usize)
                    .ok_or(INVALID_PARAMETER)?;
                packet_ranges.push(from..end);
                last_end = end;
            }
        }
        let audio = mem
            .read_bytes(buf.data, bytes as usize)
            .map_err(|_| INVALID_BUFFER)?;
        q.packets.push_back(Entry {
            buffer: addr,
            audio,
            packets: packet_ranges,
            next: 0,
        });
        buf.queued = true;
        Ok(())
    }

    /// Accept only the layout that the mono/stereo decoder actually produces.
    /// A tag-only Core Audio layout's 12-byte prefix is enough; callers using
    /// sizeof(AudioChannelLayout) may pass the padded 32-byte C structure.
    pub fn set_channel_layout(
        &mut self,
        mem: &GuestMemory,
        id: u64,
        addr: u64,
        size: u32,
    ) -> Result<(), Status> {
        let q = self.queue_mut(id)?;
        if q.running || !q.ready.is_empty() || q.pending.is_some() {
            return Err(INVALID_RUN_STATE);
        }
        if !matches!(size, 12 | 32) {
            return Err(INVALID_PROPERTY_SIZE);
        }
        if addr == 0 || !mem.is_mapped(addr, u64::from(size)) {
            return Err(INVALID_PARAMETER);
        }
        let tag = read_canonical_layout(mem, addr, q.pcm.channels())?;
        q.source_layout = Some(tag);
        Ok(())
    }

    /// No resampling, channel remixing or noninterleaved PCM in this subset.
    /// Non-null layouts are only accepted for canonical mono/stereo tag layouts.
    pub fn set_offline_format(
        &mut self,
        mem: &GuestMemory,
        id: u64,
        asbd: u64,
        layout: u64,
    ) -> Result<(), Status> {
        let q = self.queue_mut(id)?;
        if q.running || !q.ready.is_empty() || q.pending.is_some() {
            return Err(INVALID_RUN_STATE);
        }
        if asbd == 0 {
            if layout != 0 {
                return Err(INVALID_PARAMETER);
            }
            q.output = None;
            return Ok(());
        }
        let sample = Asbd::read(mem, asbd)?.output(q.pcm)?;
        if layout != 0 {
            let tag = read_canonical_layout(mem, layout, q.pcm.channels())?;
            if q.source_layout.is_some_and(|source| source != tag) {
                return Err(INVALID_PROPERTY_VALUE);
            }
        }
        q.output = Some(sample);
        Ok(())
    }

    /// Only call after a real decoder of AudioQueues::format was established.
    pub fn start_offline(&mut self, id: u64) -> Result<(), Status> {
        let q = self.queue_mut(id)?;
        q.usable()?;
        if q.output.is_none() {
            return Err(INVALID_OFFLINE_MODE);
        }
        q.running = true;
        Ok(())
    }

    /// Decoder work needs no guest memory, and can prepare PCM before Start.
    pub fn begin_decode(&mut self, id: u64) -> Result<Option<DecodeWork>, Status> {
        let next_ticket = self.ticket.checked_add(1).ok_or(MEMORY_FULL)?;
        let q = self.queue_mut(id)?;
        q.usable()?;
        if q.output.is_none() {
            return Err(INVALID_OFFLINE_MODE);
        }
        if q.pending.is_some() {
            return Err(INVALID_RUN_STATE);
        }
        if q.ready_frames() > MAX_READY_FRAMES - MAX_DECODE_BATCH_FRAMES {
            return Ok(None);
        }
        let bytes = if let Some(entry) = q.packets.front() {
            Some(entry.audio[entry.packets[entry.next].clone()].to_vec())
        } else if q.end == End::Requested {
            None
        } else {
            return Ok(None);
        };
        q.pending = Some((next_ticket, bytes.is_none()));
        self.ticket = next_ticket;
        Ok(Some(DecodeWork {
            ticket: next_ticket,
            bytes,
        }))
    }

    /// Refill means compressed buffer ownership returned, not sound audible.
    /// Run its guest callback after releasing queue state; it may enqueue again.
    /// Report a backend failure as Err(nonzero OSStatus), not empty PCM.
    pub fn complete_decode(
        &mut self,
        id: u64,
        ticket: u64,
        pcm: Result<&[f32], Status>,
    ) -> Result<Option<Refill>, Status> {
        let q = self.queue_mut(id)?;
        let (expected, finish) = q.pending.ok_or(INVALID_RUN_STATE)?;
        if ticket != expected {
            return Err(INVALID_RUN_STATE);
        }
        q.pending = None;
        let channels = usize::from(q.pcm.channels());
        let samples = match pcm {
            Ok(data)
                if data.len() % channels == 0
                    && data.len() / channels <= MAX_DECODE_BATCH_FRAMES
                    && data.iter().all(|x| x.is_finite()) =>
            {
                data
            }
            bad => {
                let code = bad.err().filter(|&s| s != 0).unwrap_or(UNSUPPORTED_FORMAT);
                q.failure = Some(code);
                return Err(code);
            }
        };
        q.ready.extend(samples.iter().copied());
        if finish {
            q.end = End::Drained;
            return Ok(None);
        }
        let entry = q.packets.front_mut().ok_or(INVALID_RUN_STATE)?;
        entry.next += 1;
        if entry.next < entry.packets.len() {
            return Ok(None);
        }
        let addr = q.packets.pop_front().unwrap().buffer;
        q.buffers.get_mut(&addr).unwrap().queued = false;
        Ok(Some(Refill {
            function: q.callback,
            args: [q.user, id, addr],
        }))
    }

    /// A frame count of zero asks to prepare all currently enqueued packets.
    /// None means unresolved work; a caller must drive actual decode or fail.
    pub fn prime_status(&self, id: u64, frames: u32) -> Result<Option<u32>, Status> {
        let q = self.queue(id)?;
        q.usable()?;
        if frames as usize > MAX_READY_FRAMES {
            return Err(INVALID_PARAMETER);
        }
        let ready = q.ready_frames() as u32;
        if (frames == 0 && q.packets.is_empty() && q.pending.is_none() && q.end != End::Requested)
            || (frames != 0 && ready >= frames)
            || q.end == End::Drained
        {
            Ok(Some(ready))
        } else {
            Ok(None)
        }
    }

    /// Begin final decoder drain after all enqueued packets. Does not fabricate
    /// PCM or drop delayed samples. An immediate reset is a separate operation.
    pub fn request_finish(&mut self, id: u64) -> Result<(), Status> {
        let q = self.queue_mut(id)?;
        q.usable()?;
        if q.end == End::Open {
            q.end = End::Requested;
        }
        Ok(())
    }

    pub fn render_into(
        &mut self,
        mem: &mut GuestMemory,
        id: u64,
        addr: u64,
        sample_time: f64,
        frames: u32,
    ) -> Result<Render, Status> {
        let q = self.queue_mut(id)?;
        q.usable()?;
        let output = q.output.ok_or(INVALID_OFFLINE_MODE)?;
        if !q.running {
            return Err(INVALID_RUN_STATE);
        }
        if frames > MAX_RENDER_FRAMES
            || !(0.0..=MAX_EXACT_SAMPLE_TIME as f64).contains(&sample_time)
            || sample_time.fract() != 0.0
        {
            return Err(INVALID_PARAMETER);
        }
        let position = sample_time as u64;
        if position + u64::from(frames) > MAX_EXACT_SAMPLE_TIME {
            return Err(INVALID_PARAMETER);
        }
        // A successful initial zero-frame render may anchor this run to the
        // origin chosen by the guest. The caller still supplies the desired
        // first compressed packet; establishing the clock does not seek the
        // decoder, consume PCM, or invoke the refill callback.
        match q.position {
            Some(expected) if position == expected => {}
            None if position == 0 || frames == 0 => {}
            _ => return Err(INVALID_PARAMETER),
        }
        let buf = q.buffers.get(&addr).ok_or(INVALID_BUFFER)?;
        if buf.queued {
            return Err(BUFFER_IN_QUEUE);
        }
        buf.wire(mem, addr)?;
        let channels = usize::from(q.pcm.channels());
        let stride = channels * output.bytes();
        if frames as usize * stride > buf.capacity as usize {
            return Err(INVALID_BUFFER);
        }
        let ready = q.ready_frames();
        if ready < frames as usize && q.end != End::Drained {
            return Ok(Render::NeedInput);
        }
        let count = ready.min(frames as usize);
        let samples = count * channels;
        let next_position = position + count as u64;
        let mut encoded = Vec::with_capacity(count * stride);
        for in_sample in q.ready.iter().take(samples) {
            output.append(*in_sample, &mut encoded);
        }
        if !encoded.is_empty() {
            mem.write_bytes(buf.data, &encoded)
                .map_err(|_| INVALID_BUFFER)?;
        }
        mem.write_u32(addr + 16, encoded.len() as u32)
            .map_err(|_| INVALID_BUFFER)?;
        q.ready.drain(..samples);
        q.position = Some(next_position);
        Ok(Render::Frames(count as u32))
    }

    /// Drop queued buffers and PCM without claiming they were played. The
    /// caller must also reset the associated decoder before beginning again.
    pub fn reset(&mut self, id: u64) -> Result<(), Status> {
        let q = self.queue_mut(id)?;
        q.running = false;
        q.packets.clear();
        q.ready.clear();
        q.pending = None;
        q.position = None;
        q.end = End::Open;
        q.failure = None;
        for buf in q.buffers.values_mut() {
            buf.queued = false;
        }
        Ok(())
    }

    pub fn can_dispose_immediately(&self, id: u64) -> Result<bool, Status> {
        let q = self.queue(id)?;
        Ok(q.packets.is_empty() && q.ready.is_empty() && q.pending.is_none())
    }

    pub fn dispose(&mut self, mem: &mut GuestMemory, id: u64) -> Result<(), Status> {
        let q = self.queues.remove(&id).ok_or(INVALID_PARAMETER)?;
        for (addr, buf) in q.buffers {
            self.allocation -= buf.allocation;
            mem.release_scratch(addr);
        }
        mem.release_scratch(id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASBD: u64 = 0x1000;
    const CB: u64 = 0x1100;
    const USER: u64 = 0x2233;
    const DESC: u64 = 0x1200;

    fn asbd(mem: &mut GuestMemory, p: u64, format: [u8; 4], words: [u32; 7]) {
        mem.write_u64(p, 44_100f64.to_bits()).unwrap();
        mem.write_u32(p + 8, u32::from_be_bytes(format)).unwrap();
        for (i, word) in words.into_iter().enumerate() {
            mem.write_u32(p + 12 + i as u64 * 4, word).unwrap();
        }
    }

    fn demo() -> (AudioQueues, GuestMemory, u64) {
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        asbd(&mut mem, ASBD, *b".mp3", [0, 0, 1152, 0, 2, 0, 0]);
        let mut queues = AudioQueues::default();
        let id = queues.new_output(&mut mem, ASBD, CB, USER).unwrap();
        (queues, mem, id)
    }

    fn description(mem: &mut GuestMemory, p: u64, offset: i64, size: u32) {
        mem.write_u64(p, offset as u64).unwrap();
        mem.write_u32(p + 8, 0).unwrap();
        mem.write_u32(p + 12, size).unwrap();
    }

    fn load(
        queues: &mut AudioQueues,
        mem: &mut GuestMemory,
        id: u64,
        bytes: &[u8],
        packet_capacity: u32,
    ) -> u64 {
        let buf = queues
            .allocate_buffer(mem, id, 64, packet_capacity)
            .unwrap();
        let data = mem.read_u64(buf + 8).unwrap();
        mem.write_bytes(data, bytes).unwrap();
        mem.write_u32(buf + 16, bytes.len() as u32).unwrap();
        buf
    }

    fn configure(queues: &mut AudioQueues, mem: &mut GuestMemory, id: u64, flags: u32, bits: u32) {
        let stride = bits / 8 * 2;
        asbd(mem, ASBD, *b"lpcm", [flags, stride, 1, stride, 2, bits, 0]);
        queues.set_offline_format(mem, id, ASBD, 0).unwrap();
    }

    #[test]
    fn wire_layout_allocation_and_lifetime_are_owned_by_the_queue() {
        let (mut queues, mut mem, id) = demo();
        assert_eq!(queues.format(id).unwrap().sample_rate(), 44_100);
        assert_eq!(queues.format(id).unwrap().channels(), 2);
        let buf = queues.allocate_buffer(&mut mem, id, 61, 2).unwrap();
        let wire = mem.read_bytes(buf, 56).unwrap();
        assert_eq!(&wire[0..4], &61u32.to_le_bytes());
        let data = u64::from_le_bytes(wire[8..16].try_into().unwrap());
        assert_eq!(data, buf + 56);
        assert!(mem.is_mapped(data, 61));
        assert_eq!(&wire[16..32], &[0; 16]);
        assert_eq!(&wire[32..36], &2u32.to_le_bytes());
        let desc = u64::from_le_bytes(wire[40..48].try_into().unwrap());
        assert_eq!(desc, data + 64);
        assert!(mem.is_mapped(desc, 32));
        assert_eq!(&wire[48..56], &[0; 8]);
        assert!(queues.allocate_buffer(&mut mem, id, u32::MAX, 0).is_err());
        assert!(queues.allocate_buffer(&mut mem, id, 64, u32::MAX).is_err());
        assert_eq!(queues.start_offline(id), Err(INVALID_OFFLINE_MODE));
        let freed = queues.allocate_buffer(&mut mem, id, 16, 0).unwrap();
        queues.free_buffer(&mut mem, id, freed).unwrap();
        assert!(!mem.is_mapped(freed, 1));
        queues.dispose(&mut mem, id).unwrap();
        assert!(!mem.is_mapped(buf, 1));
        assert!(queues.allocate_buffer(&mut mem, id, 1, 0).is_err());
    }

    #[test]
    fn internal_and_external_descriptions_survive_guest_mutation_and_refill_fifo() {
        let (mut queues, mut mem, id) = demo();
        configure(&mut queues, &mut mem, id, 9, 32);
        let a = load(&mut queues, &mut mem, id, &[0xA1, 0, 0xA2, 0xA3], 2);
        let b = load(&mut queues, &mut mem, id, &[0xB1], 0);
        let inside = mem.read_u64(a + 40).unwrap();
        description(&mut mem, inside, 0, 1);
        description(&mut mem, inside + 16, 2, 2);
        mem.write_u32(a + 48, 2).unwrap();
        queues.enqueue(&mem, id, a, 0, 0).unwrap();
        assert_eq!(queues.enqueue(&mem, id, a, 0, 0), Err(BUFFER_IN_QUEUE));
        description(&mut mem, DESC, 0, 1);
        queues.enqueue(&mem, id, b, 1, DESC).unwrap();
        mem.write_u64(a + 8, 1).unwrap();
        mem.write_bytes(inside, &[0; 32]).unwrap();

        let a1 = queues.begin_decode(id).unwrap().unwrap();
        assert_eq!(a1.bytes.as_deref(), Some(&[0xA1][..]));
        assert_eq!(
            queues.complete_decode(id, a1.ticket, Ok(&[])).unwrap(),
            None
        );
        let a2 = queues.begin_decode(id).unwrap().unwrap();
        assert_eq!(a2.bytes.as_deref(), Some(&[0xA2, 0xA3][..]));
        assert!(queues.complete_decode(id, a1.ticket, Ok(&[])).is_err());
        let refill = queues
            .complete_decode(id, a2.ticket, Ok(&[0.5, -0.5]))
            .unwrap();
        assert_eq!(
            refill,
            Some(Refill {
                function: CB,
                args: [USER, id, a]
            })
        );

        // After the guest gets the refill it can enqueue a with fresh data,
        // but the already-queued second buffer still plays first.
        mem.write_u64(a + 8, a + 56).unwrap();
        description(&mut mem, inside, 0, 1);
        mem.write_u32(a + 48, 1).unwrap();
        queues.enqueue(&mem, id, a, 0, 0).unwrap();
        let pending = queues.begin_decode(id).unwrap().unwrap();
        assert_eq!(pending.bytes.as_deref(), Some(&[0xB1][..]));
        assert_eq!(
            queues
                .complete_decode(id, pending.ticket, Ok(&[]))
                .unwrap()
                .unwrap()
                .args,
            [USER, id, b]
        );
        let requeued = queues.begin_decode(id).unwrap().unwrap();
        assert_eq!(requeued.bytes.as_deref(), Some(&[0xA1][..]));
    }

    #[test]
    fn malformed_packet_ranges_pointers_and_counts_never_enter_fifo() {
        let (mut queues, mut mem, id) = demo();
        configure(&mut queues, &mut mem, id, 9, 32);
        let b = load(&mut queues, &mut mem, id, &[0; 4], 0);
        assert!(queues.enqueue(&mem, id, b, 0, 0).is_err());
        assert!(queues.enqueue(&mem, id, b, 1, 0x4000).is_err());
        assert!(queues.enqueue(&mem, id, b, 17_000, DESC).is_err());
        for (start, size) in [(-1, 1), (3, 2), (0, 0), (i64::MAX, 2)] {
            description(&mut mem, DESC, start, size);
            assert!(queues.enqueue(&mem, id, b, 1, DESC).is_err());
        }
        description(&mut mem, DESC, 0, 3);
        description(&mut mem, DESC + 16, 2, 1);
        assert!(queues.enqueue(&mem, id, b, 2, DESC).is_err());
        mem.write_u32(b + 16, 65).unwrap();
        assert!(queues.enqueue(&mem, id, b, 1, DESC).is_err());
        assert!(queues.begin_decode(id).unwrap().is_none());
    }

    #[test]
    fn offline_origin_is_exact_bounded_and_can_change_only_after_reset() {
        let (mut queues, mut mem, id) = demo();
        configure(&mut queues, &mut mem, id, 9, 32);
        let b = queues.allocate_buffer(&mut mem, id, 64, 0).unwrap();
        let data = mem.read_u64(b + 8).unwrap();
        mem.write_u32(b + 16, 8).unwrap();
        mem.write_bytes(data, &[0x7f; 8]).unwrap();
        queues.start_offline(id).unwrap();
        for time in [
            -1.0,
            f64::NAN,
            f64::INFINITY,
            1152.25,
            9_007_199_254_740_994.0,
        ] {
            assert_eq!(
                queues.render_into(&mut mem, id, b, time, 0),
                Err(INVALID_PARAMETER)
            );
        }
        assert_eq!(
            queues.render_into(&mut mem, id, b, 1152.0, 1),
            Err(INVALID_PARAMETER)
        );
        assert_eq!(
            queues.render_into(&mut mem, id, b, 1152.0, 0),
            Ok(Render::Frames(0))
        );
        assert_eq!(mem.read_u32(b + 16).unwrap(), 0);
        assert_eq!(mem.read_bytes(data, 8).unwrap(), vec![0x7f; 8]);
        assert_eq!(
            queues.render_into(&mut mem, id, b, 0.0, 0),
            Err(INVALID_PARAMETER)
        );
        assert_eq!(
            queues.render_into(&mut mem, id, b, 1152.0, 1),
            Ok(Render::NeedInput)
        );
        queues.reset(id).unwrap();
        queues.start_offline(id).unwrap();
        let limit = 9_007_199_254_740_992.0;
        assert_eq!(
            queues.render_into(&mut mem, id, b, limit, 0),
            Ok(Render::Frames(0))
        );
        assert_eq!(
            queues.render_into(&mut mem, id, b, limit, 1),
            Err(INVALID_PARAMETER)
        );
    }

    #[test]
    fn render_writes_only_real_frames_and_drains_delayed_samples_at_eos() {
        let (mut queues, mut mem, id) = demo();
        configure(&mut queues, &mut mem, id, 12, 16);
        let out = queues.allocate_buffer(&mut mem, id, 32, 0).unwrap();
        let target = mem.read_u64(out + 8).unwrap();
        mem.write_bytes(target, &[0x5A; 32]).unwrap();
        let b = load(&mut queues, &mut mem, id, &[0xA], 0);
        description(&mut mem, DESC, 0, 1);
        queues.enqueue(&mem, id, b, 1, DESC).unwrap();
        assert_eq!(queues.prime_status(id, 1).unwrap(), None);
        let work = queues.begin_decode(id).unwrap().unwrap();
        queues
            .complete_decode(id, work.ticket, Ok(&[0.5, -0.5, 1.0, -1.0]))
            .unwrap();
        assert_eq!(queues.prime_status(id, 0).unwrap(), Some(2));
        queues.start_offline(id).unwrap();
        assert_eq!(
            queues.render_into(&mut mem, id, out, 0.0, 3).unwrap(),
            Render::NeedInput
        );
        assert_eq!(mem.read_u32(out + 16).unwrap(), 0);
        assert_eq!(mem.read_bytes(target, 32).unwrap(), vec![0x5A; 32]);
        assert!(queues.render_into(&mut mem, id, out, 1.0, 1).is_err());
        queues.request_finish(id).unwrap();
        let drain = queues.begin_decode(id).unwrap().unwrap();
        assert_eq!(drain.bytes, None);
        queues
            .complete_decode(id, drain.ticket, Ok(&[0.25, -0.25]))
            .unwrap();
        assert_eq!(
            queues.render_into(&mut mem, id, out, 0.0, 5).unwrap(),
            Render::Frames(3)
        );
        assert_eq!(mem.read_u32(out + 16).unwrap(), 12);
        assert_eq!(
            mem.read_bytes(target, 16).unwrap(),
            [
                0x00, 0x40, 0x00, 0xc0, 0xff, 0x7f, 0x00, 0x80, 0x00, 0x20, 0x00, 0xe0, 0x5a, 0x5a,
                0x5a, 0x5a
            ]
        );
        assert_eq!(
            queues.render_into(&mut mem, id, out, 3.0, 4).unwrap(),
            Render::Frames(0)
        );
        assert_eq!(mem.read_u32(out + 16).unwrap(), 0);
    }

    #[test]
    fn rejects_bad_output_formats_and_decoder_results_without_exposing_samples() {
        let (mut queues, mut mem, id) = demo();
        asbd(&mut mem, ASBD, *b"lpcm", [9 | 32, 8, 1, 8, 2, 32, 0]);
        assert!(queues.set_offline_format(&mem, id, ASBD, 0).is_err());
        asbd(&mut mem, ASBD, *b"lpcm", [9, 4, 1, 4, 1, 32, 0]);
        assert!(queues.set_offline_format(&mem, id, ASBD, 0).is_err());
        configure(&mut queues, &mut mem, id, 9, 32);
        let b = load(&mut queues, &mut mem, id, &[1, 2], 0);
        description(&mut mem, DESC, 0, 2);
        queues.enqueue(&mem, id, b, 1, DESC).unwrap();
        let work = queues.begin_decode(id).unwrap().unwrap();
        assert!(queues
            .complete_decode(id, work.ticket, Ok(&[f32::NAN, 1.]))
            .is_err());
        assert!(queues.prime_status(id, 0).is_err());
        queues.reset(id).unwrap();
        assert!(queues
            .complete_decode(id, work.ticket, Ok(&[0.0, 0.0]))
            .is_err());
        assert_eq!(queues.prime_status(id, 0).unwrap(), Some(0));
    }

    #[test]
    fn fifo_backpressure_does_not_consume_the_next_packet() {
        let (mut queues, mut mem, id) = demo();
        configure(&mut queues, &mut mem, id, 9, 32);
        let b = load(&mut queues, &mut mem, id, &[1, 2, 3, 4, 5, 6, 7, 8, 9], 0);
        for i in 0..9 {
            description(&mut mem, DESC + i * 16, i as i64, 1);
        }
        queues.enqueue(&mem, id, b, 9, DESC).unwrap();
        let sample_batch = vec![0.125; 16_384];
        for byte in 1..=8 {
            let work = queues.begin_decode(id).unwrap().unwrap();
            assert_eq!(work.bytes, Some(vec![byte]));
            assert_eq!(
                queues
                    .complete_decode(id, work.ticket, Ok(&sample_batch))
                    .unwrap(),
                None
            );
        }
        assert!(queues.begin_decode(id).unwrap().is_none());
        assert_eq!(queues.prime_status(id, 1).unwrap(), Some(65_536));
        let out = queues.allocate_buffer(&mut mem, id, 8 * 8_192, 0).unwrap();
        queues.start_offline(id).unwrap();
        assert_eq!(
            queues.render_into(&mut mem, id, out, 0.0, 8_192).unwrap(),
            Render::Frames(8_192)
        );
        let data = mem.read_u64(out + 8).unwrap();
        assert_eq!(mem.read_u32(data).unwrap(), 0.125f32.to_bits());
        let next = queues.begin_decode(id).unwrap().unwrap();
        assert_eq!(next.bytes, Some(vec![9]));
    }
}
