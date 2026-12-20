//! Output-only iOS RemoteIO state and guest render-callback ABI.
//! Device work and execution of ARM instructions belong to the owning Machine.
//! Do not expose this provider before that pump is connected to a real output.
use wineglass_host::audio_output::PcmFormat;
use wineglass_runtime::memory::GuestMemory;

pub type Status = i32;
const PARAM: Status = -50;
const INVALID_PROPERTY: Status = -10879;
const INVALID_ELEMENT: Status = -10877;
const NO_CONNECTION: Status = -10876;
const TOO_MANY_FRAMES: Status = -10874;
const FORMAT_NOT_SUPPORTED: Status = -10868;
const UNINITIALIZED: Status = -10867;
const INVALID_SCOPE: Status = -10866;
const BUSY: Status = -10863;
const COMPONENT: u64 = 0x4155_0001;
const STREAM: u32 = 8;
const MAX_FRAMES: u32 = 14;
pub(super) const CHANNEL_LAYOUT: u32 = 19;
const SET_CALLBACK: u32 = 23;
const ENABLE_IO: u32 = 2003;
const GLOBAL: u32 = 0;
const INPUT: u32 = 1;
const OUTPUT: u32 = 2;
const SLICE_LIMIT: u32 = 4096;
const LPCM: u32 = u32::from_be_bytes(*b"lpcm");

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}
fn one_word(b: &[u8]) -> Result<u32, Status> {
    Ok(u32::from_le_bytes(b.try_into().map_err(|_| PARAM)?))
}

#[derive(Clone, Copy, Debug)]
enum Sample {
    F32,
    I16,
}
#[derive(Clone, Copy, Debug)]
struct Format {
    pcm: PcmFormat,
    sample: Sample,
}
impl Format {
    fn stride(self) -> u32 {
        u32::from(self.pcm.channels()) * self.sample_bytes()
    }
    fn sample_bytes(self) -> u32 {
        match self.sample {
            Sample::F32 => 4,
            Sample::I16 => 2,
        }
    }
    fn flags(self) -> u32 {
        match self.sample {
            Sample::F32 => 1 | 8,
            Sample::I16 => 4 | 8,
        }
    }
    fn encode(self) -> Vec<u8> {
        let mut b = Vec::with_capacity(40);
        b.extend_from_slice(&f64::from(self.pcm.sample_rate()).to_le_bytes());
        for v in [
            LPCM,
            self.flags(),
            self.stride(),
            1,
            self.stride(),
            u32::from(self.pcm.channels()),
            8 * self.sample_bytes(),
            0,
        ] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        b
    }
    fn decode(b: &[u8]) -> Result<Self, Status> {
        if b.len() != 40 {
            return Err(PARAM);
        }
        let rate = f64::from_bits(u64_at(b, 0));
        if !rate.is_finite()
            || rate.fract() != 0.0
            || !(8000.0..=192000.0).contains(&rate)
            || u32_at(b, 8) != LPCM
        {
            return Err(FORMAT_NOT_SUPPORTED);
        }
        let channels = u16::try_from(u32_at(b, 28)).map_err(|_| FORMAT_NOT_SUPPORTED)?;
        let pcm = PcmFormat::new(rate as u32, channels).map_err(|_| FORMAT_NOT_SUPPORTED)?;
        let sample = match (u32_at(b, 12), u32_at(b, 32)) {
            (9, 32) => Sample::F32,
            (12, 16) => Sample::I16,
            _ => return Err(FORMAT_NOT_SUPPORTED),
        };
        let f = Self { pcm, sample };
        if u32_at(b, 16) != f.stride()
            || u32_at(b, 20) != 1
            || u32_at(b, 24) != f.stride()
            || u32_at(b, 36) != 0
        {
            return Err(FORMAT_NOT_SUPPORTED);
        }
        Ok(f)
    }
}

// AudioChannelLayout has a 12-byte header followed by 20-byte descriptions.
// The Apple C declaration includes one array slot even for a predefined tag.
const USE_DESCRIPTIONS: u32 = 0;
const USE_BITMAP: u32 = 1 << 16;
const MONO_TAG: u32 = (100 << 16) | 1;
const STEREO_TAG: u32 = (101 << 16) | 2;
const HEADPHONES_TAG: u32 = (102 << 16) | 2;
const LEFT: u32 = 1;
const RIGHT: u32 = 2;
const CENTER: u32 = 3;
const MONO_LABEL: u32 = 42;

#[derive(Clone, Copy, Debug)]
struct ChannelLayout {
    tag: u32,
    bitmap: u32,
    labels: [u32; 2],
    descriptions: u16,
    channels: u16,
    size: usize,
}

impl ChannelLayout {
    fn default_for(channels: u16) -> Self {
        Self {
            tag: if channels == 1 { MONO_TAG } else { STEREO_TAG },
            bitmap: 0,
            labels: [0; 2],
            descriptions: 0,
            channels,
            size: 12,
        }
    }

    fn decode(bytes: &[u8]) -> Result<Self, Status> {
        if !matches!(bytes.len(), 12 | 32 | 52) {
            return Err(PARAM);
        }
        let tag = u32_at(bytes, 0);
        let count = u32_at(bytes, 8);
        let mut layout = Self {
            tag,
            bitmap: 0,
            labels: [0; 2],
            descriptions: 0,
            channels: 0,
            size: bytes.len(),
        };
        match tag {
            USE_DESCRIPTIONS => {
                if !(1..=2).contains(&count) || bytes.len() != 12 + count as usize * 20 {
                    return Err(PARAM);
                }
                for (i, label) in layout.labels.iter_mut().take(count as usize).enumerate() {
                    let offset = 12 + i * 20;
                    *label = u32_at(bytes, offset);
                    // Coordinate-routed layouts are unsupported; standard labels
                    // below imply absolute channels. Never echo unused coordinates.
                    if u32_at(bytes, offset + 4) != 0 {
                        return Err(FORMAT_NOT_SUPPORTED);
                    }
                }
                layout.channels = match (count, layout.labels) {
                    (1, [MONO_LABEL | CENTER, 0]) => 1,
                    (2, [LEFT, RIGHT]) => 2,
                    _ => return Err(FORMAT_NOT_SUPPORTED),
                };
                layout.descriptions = count as u16;
            }
            USE_BITMAP | MONO_TAG | STEREO_TAG | HEADPHONES_TAG => {
                if count != 0 || !matches!(bytes.len(), 12 | 32) {
                    return Err(PARAM);
                }
                layout.channels = match tag {
                    MONO_TAG => 1,
                    STEREO_TAG | HEADPHONES_TAG => 2,
                    _ => {
                        layout.bitmap = u32_at(bytes, 4);
                        match layout.bitmap {
                            0b100 => 1, // front center
                            0b011 => 2, // front left and front right
                            _ => return Err(FORMAT_NOT_SUPPORTED),
                        }
                    }
                };
            }
            _ => return Err(FORMAT_NOT_SUPPORTED),
        }
        Ok(layout)
    }

    fn encode(self) -> Vec<u8> {
        let mut bytes = vec![0; self.size];
        for (i, word) in [self.tag, self.bitmap, u32::from(self.descriptions)]
            .into_iter()
            .enumerate()
        {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        for (i, label) in self
            .labels
            .into_iter()
            .take(self.descriptions as usize)
            .enumerate()
        {
            let offset = 12 + i * 20;
            bytes[offset..offset + 4].copy_from_slice(&label.to_le_bytes());
        }
        bytes
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Configuring,
    Initialized,
    Running,
}
#[derive(Debug)]
struct Pending {
    base: u64,
    frames: u32,
}
#[derive(Debug)]
struct Unit {
    id: u64,
    phase: Phase,
    format: Format,
    channel_layout: Option<ChannelLayout>,
    max_frames: u32,
    callback: Option<(u64, u64)>,
    output_enabled: bool,
    next_sample: u64,
    pending: Option<Pending>,
}

/// At most one output unit per emulated process. Handles are opaque, not host pointers.
#[derive(Debug, Default)]
pub struct RemoteIo {
    serial: u32,
    unit: Option<Unit>,
}

/// The caller executes this function as an ordinary ARM64 guest function,
/// without holding the framework lock, then calls finish_render or abort_render.
#[must_use]
#[derive(Debug)]
pub struct GuestRenderCall {
    pub function: u64,
    pub args: [u64; 6],
}

impl RemoteIo {
    /// An installed, wired provider must opt in explicitly. A zero word is
    /// a wildcard for type/subtype/manufacturer, not a bypass for flagsMask.
    pub fn find_next(&self, previous: u64, description: &[u8], available: bool) -> u64 {
        if !available || previous != 0 || description.len() != 20 {
            return 0;
        }
        let actual = [
            u32::from_be_bytes(*b"auou"),
            u32::from_be_bytes(*b"rioc"),
            u32::from_be_bytes(*b"appl"),
        ];
        for (i, w) in actual.into_iter().enumerate() {
            let req = u32_at(description, i * 4);
            if req != 0 && req != w {
                return 0;
            }
        }
        if u32_at(description, 12) & u32_at(description, 16) != 0 {
            0
        } else {
            COMPONENT
        }
    }
    pub fn new_instance(&mut self, component: u64) -> Result<u64, Status> {
        if component != COMPONENT {
            return Err(PARAM);
        }
        if self.unit.is_some() {
            return Err(BUSY);
        }
        self.serial = self.serial.checked_add(1).ok_or(BUSY)?;
        let id = 0x4155_0000_0000 | u64::from(self.serial);
        self.unit = Some(Unit {
            id,
            phase: Phase::Configuring,
            // Requested input format until the client selects another one.
            format: Format {
                pcm: PcmFormat::new(44_100, 2).expect("constant valid PCM format"),
                sample: Sample::F32,
            },
            channel_layout: None,
            max_frames: SLICE_LIMIT,
            callback: None,
            output_enabled: true,
            next_sample: 0,
            pending: None,
        });
        Ok(id)
    }
    fn unit(&self, id: u64) -> Result<&Unit, Status> {
        self.unit.as_ref().filter(|u| u.id == id).ok_or(PARAM)
    }
    fn unit_mut(&mut self, id: u64) -> Result<&mut Unit, Status> {
        self.unit.as_mut().filter(|u| u.id == id).ok_or(PARAM)
    }
    pub fn set_property(
        &mut self,
        id: u64,
        property: u32,
        scope: u32,
        element: u32,
        data: &[u8],
    ) -> Result<(), Status> {
        let u = self.unit_mut(id)?;
        if u.phase != Phase::Configuring {
            return Err(BUSY);
        }
        match property {
            STREAM if scope == INPUT && element == 0 => {
                let format = Format::decode(data)?;
                if u.channel_layout
                    .is_some_and(|layout| layout.channels != format.pcm.channels())
                {
                    return Err(FORMAT_NOT_SUPPORTED);
                }
                u.format = format;
            }
            CHANNEL_LAYOUT if scope == INPUT && element == 0 => {
                let layout = ChannelLayout::decode(data)?;
                if layout.channels != u.format.pcm.channels() {
                    return Err(FORMAT_NOT_SUPPORTED);
                }
                u.channel_layout = Some(layout);
            }
            // RemoteIO uses Global/bus 0 for speaker playout as well as the
            // generic input-side registration. Both store the same callback.
            SET_CALLBACK if matches!(scope, GLOBAL | INPUT) && element == 0 => {
                if data.len() != 16 {
                    return Err(PARAM);
                }
                let func = u64_at(data, 0);
                if func % 4 != 0 {
                    return Err(PARAM);
                }
                u.callback = (func != 0).then(|| (func, u64_at(data, 8)));
            }
            MAX_FRAMES if scope == GLOBAL && element == 0 => {
                let n = one_word(data)?;
                if n == 0 || n > SLICE_LIMIT {
                    return Err(TOO_MANY_FRAMES);
                }
                u.max_frames = n;
            }
            ENABLE_IO if (scope == OUTPUT && element == 0) || (scope == INPUT && element == 1) => {
                let on = one_word(data)?;
                if on > 1 {
                    return Err(PARAM);
                }
                if element == 1 && on != 0 {
                    return Err(NO_CONNECTION);
                } // no microphone provider
                if element == 0 {
                    u.output_enabled = on != 0;
                }
            }
            _ => return Err(property_error(property, scope, element)),
        }
        Ok(())
    }
    /// Returns exact ABI bytes. The stub wrapper checks ioDataSize/destination
    /// before writing either one. No hardware-side format is fabricated.
    pub fn get_property(
        &self,
        id: u64,
        property: u32,
        scope: u32,
        element: u32,
    ) -> Result<Vec<u8>, Status> {
        let u = self.unit(id)?;
        match (property, scope, element) {
            (STREAM, INPUT, 0) => Ok(u.format.encode()),
            (CHANNEL_LAYOUT, INPUT, 0) => Ok(u
                .channel_layout
                .unwrap_or_else(|| ChannelLayout::default_for(u.format.pcm.channels()))
                .encode()),
            (MAX_FRAMES, GLOBAL, 0) => Ok(u.max_frames.to_le_bytes().to_vec()),
            (ENABLE_IO, OUTPUT, 0) => Ok(u32::from(u.output_enabled).to_le_bytes().to_vec()),
            (ENABLE_IO, INPUT, 1) => Ok(0u32.to_le_bytes().to_vec()),
            _ => Err(property_error(property, scope, element)),
        }
    }
    pub fn initialize(&mut self, id: u64) -> Result<(), Status> {
        let u = self.unit_mut(id)?;
        if u.phase == Phase::Running {
            return Err(BUSY);
        }
        if !u.output_enabled || u.callback.is_none() {
            return Err(NO_CONNECTION);
        }
        u.phase = Phase::Initialized;
        Ok(())
    }
    /// open_endpoint must synchronously verify that the host opened a device in
    /// this exact rate/channel layout and the callback pump exists. No silent sink.
    pub fn start(
        &mut self,
        id: u64,
        open_endpoint: impl FnOnce(PcmFormat) -> bool,
    ) -> Result<(), Status> {
        let u = self.unit_mut(id)?;
        match u.phase {
            Phase::Configuring => return Err(UNINITIALIZED),
            Phase::Running => return Ok(()),
            Phase::Initialized => {}
        }
        if !open_endpoint(u.format.pcm) {
            return Err(NO_CONNECTION);
        }
        u.next_sample = 0;
        u.phase = Phase::Running;
        Ok(())
    }
    /// Commit only after the actual host stop has completed; caller owns its sink.
    pub fn stop(&mut self, id: u64) -> Result<(), Status> {
        let u = self.unit_mut(id)?;
        if u.pending.is_some() {
            return Err(BUSY);
        }
        if u.phase == Phase::Running {
            u.phase = Phase::Initialized;
        }
        Ok(())
    }
    pub fn uninitialize(&mut self, id: u64) -> Result<(), Status> {
        let u = self.unit_mut(id)?;
        if u.phase == Phase::Running {
            return Err(BUSY);
        }
        u.phase = Phase::Configuring;
        Ok(())
    }
    pub fn dispose(&mut self, id: u64) -> Result<(), Status> {
        if self.unit(id)?.phase == Phase::Running {
            return Err(BUSY);
        }
        self.unit = None;
        Ok(())
    }
    /// Layout: flags@0, aligned AudioTimeStamp@8 (64 bytes), ABL@72
    /// (24 bytes, one interleaved buffer), PCM@96. New sparse scratch is zeroed.
    pub fn prepare_render(
        &mut self,
        id: u64,
        frames: u32,
        mem: &mut GuestMemory,
    ) -> Result<GuestRenderCall, Status> {
        let u = self.unit_mut(id)?;
        if u.phase != Phase::Running {
            return Err(UNINITIALIZED);
        }
        if u.pending.is_some() {
            return Err(BUSY);
        }
        if frames == 0 || frames > u.max_frames {
            return Err(TOO_MANY_FRAMES);
        }
        let (function, ctx) = u.callback.ok_or(NO_CONNECTION)?;
        if !mem.is_mapped(function, 4) {
            return Err(PARAM);
        }
        let bytes = frames * u.format.stride();
        let base = mem.allocate_scratch(96 + u64::from(bytes)).ok_or(BUSY)?;
        let ts = base + 8;
        let abl = base + 72;
        let mut header = [0u8; 96];
        header[8..16].copy_from_slice(&(u.next_sample as f64).to_le_bytes());
        header[64..68].copy_from_slice(&1u32.to_le_bytes()); // SampleTimeValid
        header[72..76].copy_from_slice(&1u32.to_le_bytes());
        header[80..84].copy_from_slice(&u32::from(u.format.pcm.channels()).to_le_bytes());
        header[84..88].copy_from_slice(&bytes.to_le_bytes());
        header[88..96].copy_from_slice(&(base + 96).to_le_bytes());
        if mem.write_bytes(base, &header).is_err() {
            mem.release_scratch(base);
            return Err(PARAM);
        }
        u.pending = Some(Pending { base, frames });
        Ok(GuestRenderCall {
            function,
            args: [ctx, base, ts, 0, u64::from(frames), abl],
        })
    }
    pub fn abort_render(&mut self, id: u64, mem: &mut GuestMemory) -> Result<(), Status> {
        let p = self.unit_mut(id)?.pending.take().ok_or(PARAM)?;
        mem.release_scratch(p.base);
        Ok(())
    }
    /// Validate the returned ABL before converting the guest's data into
    /// interleaved Float32. Return errors, including the callback's own OSStatus,
    /// without enqueueing samples. Scratch is always released.
    pub fn finish_render(
        &mut self,
        id: u64,
        callback_status: Status,
        mem: &mut GuestMemory,
    ) -> Result<Vec<f32>, Status> {
        let u = self.unit_mut(id)?;
        let p = u.pending.take().ok_or(PARAM)?;
        let result = if callback_status != 0 {
            Err(callback_status)
        } else {
            read_pcm(mem, &p, u.format)
        };
        mem.release_scratch(p.base);
        if result.is_ok() {
            u.next_sample = u.next_sample.saturating_add(u64::from(p.frames));
        }
        result
    }
}

fn property_error(p: u32, scope: u32, element: u32) -> Status {
    match p {
        STREAM | CHANNEL_LAYOUT if scope != INPUT => INVALID_SCOPE,
        SET_CALLBACK if !matches!(scope, GLOBAL | INPUT) => INVALID_SCOPE,
        MAX_FRAMES if scope != GLOBAL => INVALID_SCOPE,
        ENABLE_IO if scope != INPUT && scope != OUTPUT => INVALID_SCOPE,
        STREAM | CHANNEL_LAYOUT | SET_CALLBACK | MAX_FRAMES if element != 0 => INVALID_ELEMENT,
        ENABLE_IO if (scope, element) != (INPUT, 1) && (scope, element) != (OUTPUT, 0) => {
            INVALID_ELEMENT
        }
        _ => INVALID_PROPERTY,
    }
}
fn read_pcm(mem: &GuestMemory, p: &Pending, format: Format) -> Result<Vec<f32>, Status> {
    let bytes = p.frames * format.stride();
    let samples = (p.frames * u32::from(format.pcm.channels())) as usize;
    if mem.read_u32(p.base).map_err(|_| PARAM)? & (1 << 4) != 0 {
        return Ok(vec![0.; samples]);
    }
    let abl = mem.read_bytes(p.base + 72, 24).map_err(|_| PARAM)?;
    if u32_at(&abl, 0) != 1
        || u32_at(&abl, 8) != u32::from(format.pcm.channels())
        || u32_at(&abl, 12) != bytes
    {
        return Err(PARAM);
    }
    let ptr = u64_at(&abl, 16);
    if ptr == 0 {
        return Err(PARAM);
    }
    let payload = mem.read_bytes(ptr, bytes as usize).map_err(|_| PARAM)?;
    match format.sample {
        Sample::F32 => {
            let mut out = Vec::with_capacity(payload.len() / 4);
            let mut finite = true;
            for w in payload.chunks_exact(4) {
                let f = f32::from_le_bytes([w[0], w[1], w[2], w[3]]);
                finite &= f.is_finite();
                out.push(f);
            }
            if finite {
                Ok(out)
            } else {
                Err(PARAM)
            }
        }
        Sample::I16 => Ok(payload
            .chunks_exact(2)
            .map(|w| f32::from(i16::from_le_bytes([w[0], w[1]])) / 32768.0)
            .collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn desc() -> [u8; 20] {
        let mut d = [0; 20];
        for (i, word) in [
            u32::from_be_bytes(*b"auou"),
            u32::from_be_bytes(*b"rioc"),
            u32::from_be_bytes(*b"appl"),
        ]
        .into_iter()
        .enumerate()
        {
            d[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        d
    }
    fn instance() -> (RemoteIo, u64) {
        let mut a = RemoteIo::default();
        let c = a.find_next(0, &desc(), true);
        assert_ne!(c, 0);
        let id = a.new_instance(c).unwrap();
        (a, id)
    }
    fn configure(a: &mut RemoteIo, id: u64) {
        let mut cb = [0u8; 16];
        cb[..8].copy_from_slice(&0x1000u64.to_le_bytes());
        cb[8..].copy_from_slice(&0x3456u64.to_le_bytes());
        a.set_property(id, 23, 1, 0, &cb).unwrap();
    }
    #[test]
    fn matches_component_only_when_wired_and_only_once() {
        let a = RemoteIo::default();
        let mut d = desc();
        assert_eq!(a.find_next(0, &d, false), 0);
        let c = a.find_next(0, &d, true);
        assert_ne!(c, 0);
        assert_eq!(a.find_next(c, &d, true), 0);
        assert_eq!(a.find_next(0, &[0; 20], true), c);
        d[0] ^= 1;
        assert_eq!(a.find_next(0, &d, true), 0);
        d = desc();
        d[12] = 1;
        d[16] = 1;
        assert_eq!(a.find_next(0, &d, true), 0);
        assert_eq!(a.find_next(0, &d[..19], true), 0);
    }
    #[test]
    fn start_needs_callback_and_successful_host_open() {
        let (mut a, id) = instance();
        assert!(a.initialize(id).is_err());
        configure(&mut a, id);
        a.initialize(id).unwrap();
        assert!(a.start(id, |_| false).is_err());
        let mut m = GuestMemory::new();
        assert!(a.prepare_render(id, 2, &mut m).is_err());
        a.start(id, |f| f.channels() == 2 && f.sample_rate() == 44_100)
            .unwrap();
        assert!(a.set_property(id, 23, 1, 0, &[0; 16]).is_err());
        a.stop(id).unwrap();
        a.uninitialize(id).unwrap();
        a.dispose(id).unwrap();
        assert!(a.initialize(id).is_err());
    }
    #[test]
    fn property_roundtrip_rejects_bad_formats_and_scope() {
        let (mut a, id) = instance();
        let mut b = a.get_property(id, 8, 1, 0).unwrap();
        assert_eq!(b.len(), 40);
        assert_eq!(&b[8..12], &u32::from_be_bytes(*b"lpcm").to_le_bytes());
        b[..8].copy_from_slice(&48000f64.to_le_bytes());
        a.set_property(id, 8, 1, 0, &b).unwrap();
        assert_eq!(a.get_property(id, 8, 1, 0).unwrap(), b);
        assert!(a.set_property(id, 8, 1, 1, &b).is_err());
        let mut wrong = b.clone();
        wrong[12] |= 0x20;
        assert!(a.set_property(id, 8, 1, 0, &wrong).is_err());
        assert!(a.set_property(id, 8, 1, 0, &b[..36]).is_err());
        assert_eq!(a.get_property(id, 8, 1, 0).unwrap(), b);
        assert!(a.set_property(id, 2003, 1, 1, &1u32.to_le_bytes()).is_err());
    }
    #[test]
    fn guest_arm64_abi_and_real_pcm_are_preserved() {
        let (mut a, id) = instance();
        configure(&mut a, id);
        a.initialize(id).unwrap();
        a.start(id, |_| true).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 4);
        let c = a.prepare_render(id, 2, &mut m).unwrap();
        let [ctx, flags, ts, bus, frames, abl] = c.args;
        assert_eq!((c.function, ctx, bus, frames), (0x1000, 0x3456, 0, 2));
        assert_eq!(m.read_u32(flags).unwrap(), 0);
        assert_eq!(m.read_u32(ts + 56).unwrap(), 1);
        assert_eq!(m.read_u64(ts).unwrap(), 0f64.to_bits());
        assert_eq!(m.read_u32(abl).unwrap(), 1);
        assert_eq!(m.read_u32(abl + 8).unwrap(), 2);
        assert_eq!(m.read_u32(abl + 12).unwrap(), 16);
        let data = m.read_u64(abl + 16).unwrap();
        let bytes: Vec<_> = [0.0f32, -0.25, 1.0, 0.75]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        m.write_bytes(data, &bytes).unwrap();
        assert!(a.prepare_render(id, 2, &mut m).is_err());
        assert_eq!(
            a.finish_render(id, 0, &mut m).unwrap(),
            [0.0, -0.25, 1.0, 0.75]
        );
        assert!(!m.is_mapped(abl, 24));
        let next = a.prepare_render(id, 1, &mut m).unwrap();
        assert_eq!(m.read_u64(next.args[2]).unwrap(), 2f64.to_bits());
        m.write_u32(next.args[1], 1 << 4).unwrap();
        assert_eq!(a.finish_render(id, 0, &mut m).unwrap(), [0.0, 0.0]);
    }
    #[test]
    fn invalid_guest_reply_frees_scratch_and_refuses_audio() {
        let (mut a, id) = instance();
        configure(&mut a, id);
        a.initialize(id).unwrap();
        a.start(id, |_| true).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 4);
        assert!(a.prepare_render(id, 4097, &mut m).is_err());
        let c = a.prepare_render(id, 16, &mut m).unwrap();
        m.write_u64(c.args[5] + 16, 0x1234).unwrap();
        assert!(a.finish_render(id, 0, &mut m).is_err());
        assert!(!m.is_mapped(c.args[5], 24));
        let c = a.prepare_render(id, 16, &mut m).unwrap();
        assert_eq!(a.finish_render(id, -123, &mut m), Err(-123));
        assert!(!m.is_mapped(c.args[5], 24));
        let c = a.prepare_render(id, 16, &mut m).unwrap();
        a.abort_render(id, &mut m).unwrap();
        assert!(!m.is_mapped(c.args[5], 24));
    }
    #[test]
    fn signed_mono_guest_output_reaches_actual_host_ring() {
        let (mut a, id) = instance();
        let mut b = a.get_property(id, 8, 1, 0).unwrap();
        for (off, v) in [(12usize, 12u32), (16, 2), (24, 2), (28, 1), (32, 16)] {
            b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        }
        a.set_property(id, 8, 1, 0, &b).unwrap();
        configure(&mut a, id);
        a.initialize(id).unwrap();
        let mut endpoints = None;
        a.start(id, |pcm| {
            endpoints = wineglass_host::audio_output::pcm_ring(pcm, 8).ok();
            endpoints.is_some()
        })
        .unwrap();
        let (mut tx, mut rx) = endpoints.unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 4);
        m.map_region(0x2000, 6);
        let c = a.prepare_render(id, 3, &mut m).unwrap();
        let b: Vec<_> = [-32768i16, 16384, 32767]
            .into_iter()
            .flat_map(i16::to_le_bytes)
            .collect();
        m.write_bytes(0x2000, &b).unwrap();
        m.write_u64(c.args[5] + 16, 0x2000).unwrap();
        let samples = a.finish_render(id, 0, &mut m).unwrap();
        tx.try_push(&samples).unwrap();
        let mut played = [0f32; 3];
        rx.read_into(&mut played).unwrap();
        assert_eq!(played, [-1., 0.5, 32767. / 32768.]);
    }

    #[test]
    fn nonfinite_float_is_not_enqueued_and_stale_instances_are_rejected() {
        let (mut a, id) = instance();
        configure(&mut a, id);
        a.initialize(id).unwrap();
        a.start(id, |_| true).unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 4);
        let c = a.prepare_render(id, 1, &mut m).unwrap();
        let ptr = m.read_u64(c.args[5] + 16).unwrap();
        m.write_u32(ptr, f32::NAN.to_bits()).unwrap();
        assert!(a.finish_render(id, 0, &mut m).is_err());
        a.stop(id).unwrap();
        a.dispose(id).unwrap();
        let c = a.find_next(0, &desc(), true);
        let newer = a.new_instance(c).unwrap();
        assert_ne!(id, newer);
        assert!(a.initialize(id).is_err());
    }
    #[test]
    fn channel_layout_abi_preserves_stereo_and_validates_geometry() {
        let (mut a, id) = instance();
        let mut layout = vec![0; 32];
        layout[..4].copy_from_slice(&((101u32 << 16) | 2).to_le_bytes());
        layout[12..].fill(0xa5); // C's one unused description slot for a tagged layout
        a.set_property(id, 19, 1, 0, &layout).unwrap();
        layout[12..].fill(0);
        assert_eq!(a.get_property(id, 19, 1, 0).unwrap(), layout);
        assert_eq!(a.set_property(id, 19, 0, 0, &layout), Err(-10866));
        assert_eq!(a.set_property(id, 19, 1, 1, &layout), Err(-10877));
        assert!(a.set_property(id, 19, 1, 0, &layout[..11]).is_err());
        let mut wrong = layout.clone();
        wrong[..4].copy_from_slice(&((100u32 << 16) | 1).to_le_bytes());
        assert!(a.set_property(id, 19, 1, 0, &wrong).is_err());
        wrong[..4].copy_from_slice(&((103u32 << 16) | 2).to_le_bytes()); // matrix encoding isn't ordinary L/R
        assert!(a.set_property(id, 19, 1, 0, &wrong).is_err());
        assert_eq!(a.get_property(id, 19, 1, 0).unwrap(), layout);
    }

    #[test]
    fn channel_layout_accepts_true_stereo_bitmap_and_ordered_labels_only() {
        let (mut a, id) = instance();
        let mut bitmap = [0u8; 12];
        bitmap[..4].copy_from_slice(&(1u32 << 16).to_le_bytes());
        bitmap[4..8].copy_from_slice(&3u32.to_le_bytes()); // FL/FR bitmap
        a.set_property(id, 19, 1, 0, &bitmap).unwrap();
        assert_eq!(a.get_property(id, 19, 1, 0).unwrap(), bitmap);
        bitmap[4..8].copy_from_slice(&5u32.to_le_bytes()); // FL and center are not stereo
        assert!(a.set_property(id, 19, 1, 0, &bitmap).is_err());
        let mut desc = [0u8; 52];
        desc[8..12].copy_from_slice(&2u32.to_le_bytes());
        desc[12..16].copy_from_slice(&1u32.to_le_bytes());
        desc[32..36].copy_from_slice(&2u32.to_le_bytes());
        a.set_property(id, 19, 1, 0, &desc).unwrap();
        assert_eq!(a.get_property(id, 19, 1, 0).unwrap(), desc);
        desc[32..36].copy_from_slice(&1u32.to_le_bytes()); // duplicate, no true right channel
        assert!(a.set_property(id, 19, 1, 0, &desc).is_err());
        desc[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(a.set_property(id, 19, 1, 0, &desc).is_err());
    }

    #[test]
    fn underrun_after_partial_render_is_silence_filled_and_counted() {
        let (mut a, id) = instance();
        configure(&mut a, id);
        a.initialize(id).unwrap();
        let mut endpoints = None;
        a.start(id, |pcm| {
            endpoints = wineglass_host::audio_output::pcm_ring(pcm, 8).ok();
            endpoints.is_some()
        })
        .unwrap();
        let (mut tx, mut rx) = endpoints.unwrap();
        let diag = tx.diagnostics();
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 4);
        let c = a.prepare_render(id, 2, &mut m).unwrap();
        let ptr = m.read_u64(c.args[5] + 16).unwrap();
        let b: Vec<u8> = [0.5f32, -0.5, 0.25, -0.25]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        m.write_bytes(ptr, &b).unwrap();
        tx.try_push(&a.finish_render(id, 0, &mut m).unwrap())
            .unwrap();
        // Device asks for 5 frames, only 2 are queued: tail must be exact zeros.
        let mut out = [9.0f32; 10];
        let r = rx.read_into(&mut out).unwrap();
        assert_eq!((r.read_frames, r.silence_frames), (2, 3));
        assert_eq!(out, [0.5, -0.5, 0.25, -0.25, 0., 0., 0., 0., 0., 0.]);
        assert_eq!(diag.underrun_frames(), 3);
    }
    /// Run with `cargo test -p wineglass-frameworks --offline --locked
    /// pump_cost_bench -- --ignored --nocapture`. Prints per-stage ns/pump.
    #[test]
    #[ignore]
    fn pump_cost_bench() {
        use std::time::Instant;
        let (mut a, id) = instance();
        configure(&mut a, id);
        a.initialize(id).unwrap();
        let mut endpoints = None;
        a.start(id, |pcm| {
            endpoints = wineglass_host::audio_output::pcm_ring(pcm, 8192).ok();
            endpoints.is_some()
        })
        .unwrap();
        let (mut tx, mut rx) = endpoints.unwrap();
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 4);
        let frames = 256u32;
        let payload: Vec<u8> = (0..frames * 2)
            .flat_map(|i| (((i % 64) as f32) / 128.0 - 0.25).to_le_bytes())
            .collect();
        let n = 2000u32;
        let (mut prep, mut fin, mut push, mut pull) = (0u128, 0u128, 0u128, 0u128);
        let mut out = vec![0f32; frames as usize * 2];
        for _ in 0..n {
            let t = Instant::now();
            let c = a.prepare_render(id, frames, &mut m).unwrap();
            prep += t.elapsed().as_nanos();
            let ptr = m.read_u64(c.args[5] + 16).unwrap();
            m.write_bytes(ptr, &payload).unwrap();
            let t = Instant::now();
            let s = a.finish_render(id, 0, &mut m).unwrap();
            fin += t.elapsed().as_nanos();
            let t = Instant::now();
            tx.try_push(&s).unwrap();
            push += t.elapsed().as_nanos();
            let t = Instant::now();
            rx.read_into(&mut out).unwrap();
            pull += t.elapsed().as_nanos();
        }
        let n = u128::from(n);
        println!(
            "PUMP_BENCH frames={frames} prepare_ns={} finish_ns={} push_ns={} pull_ns={} total_ns={}",
            prep / n, fin / n, push / n, pull / n, (prep + fin + push + pull) / n
        );
    }
}
