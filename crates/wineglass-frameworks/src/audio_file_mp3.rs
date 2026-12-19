//! Bounded reader for callback-supplied MPEG Layer III data. No host paths.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mp3Error {
    InvalidFile,
    Unsupported,
    Limit,
    InvalidPacketOffset,
}

pub(super) const MAX_SOURCE_BYTES: usize = 32 * 1024 * 1024;

const MAX_PACKETS: usize = 500_000;
pub(super) const MP3_FILE_TYPE: u32 = u32::from_be_bytes(*b"MPG3");
const MP3_FORMAT: u32 = u32::from_be_bytes(*b".mp3");
const MONO: u32 = (100 << 16) | 1;
const STEREO: u32 = (101 << 16) | 2;

#[derive(Debug)]
pub(super) struct Mp3File {
    source: Vec<u8>,
    // Absolute byte offsets of complete contiguous frames, plus end sentinel.
    offsets: Vec<u32>,
    sample_rate: u32,
    channels: u32,
    frames_per_packet: u32,
    bitrate_bps: u32,
    max_packet: u32,
    theoretical_max_packet: u32,
    layout_tag: Option<u32>,
}

pub(super) struct PacketRead<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) descriptions: Vec<[u8; 16]>,
    pub(super) eof: bool,
}

impl Mp3File {
    pub(super) fn parse(bytes: Vec<u8>) -> Result<Self, Mp3Error> {
        if bytes.len() > MAX_SOURCE_BYTES {
            return Err(Mp3Error::Limit);
        }
        let start = skip_id3v2(&bytes)?;
        let first = Header::parse(&bytes[start..])?;
        let mut offsets = Vec::new();
        let mut cursor = start;
        let mut max_packet = 0;
        let mut bitrate_sum = 0u64;
        let mut known_layout = true;
        while cursor < bytes.len() {
            let tail = &bytes[cursor..];
            // Only a tag on a frame boundary is a trailer. A coincidental
            // "TAG" in the encoded payload does not truncate the last frame.
            if tail.len() == 128 && tail.starts_with(b"TAG") {
                break;
            }
            if offsets.len() == MAX_PACKETS {
                return Err(Mp3Error::Limit);
            }
            let frame = Header::parse(tail)?;
            if (frame.sample_rate, frame.frames_per_packet, frame.channels)
                != (first.sample_rate, first.frames_per_packet, first.channels)
            {
                return Err(Mp3Error::Unsupported);
            }
            if frame.byte_len as usize > tail.len() {
                return Err(Mp3Error::InvalidFile);
            }
            offsets.push(cursor as u32);
            cursor += frame.byte_len as usize;
            max_packet = max_packet.max(frame.byte_len);
            bitrate_sum += u64::from(frame.bitrate_kbps) * 1000;
            // MPEG dual channel represents independent channels, not a stereo
            // speaker assignment. Do not claim a layout for that stream.
            known_layout &= frame.mode != 2;
        }
        if offsets.is_empty() {
            return Err(Mp3Error::InvalidFile);
        }
        let bitrate_bps = (bitrate_sum / offsets.len() as u64) as u32;
        offsets.push(cursor as u32);
        Ok(Self {
            source: bytes,
            offsets,
            sample_rate: first.sample_rate,
            channels: first.channels,
            frames_per_packet: first.frames_per_packet,
            bitrate_bps,
            max_packet,
            theoretical_max_packet: first.theoretical_max_packet,
            layout_tag: known_layout.then_some(if first.channels == 1 { MONO } else { STEREO }),
        })
    }

    pub(super) fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    pub(super) fn channels(&self) -> u32 {
        self.channels
    }
    pub(super) fn frames_per_packet(&self) -> u32 {
        self.frames_per_packet
    }
    pub(super) fn bitrate_bps(&self) -> u32 {
        self.bitrate_bps
    }

    fn count(&self) -> usize {
        self.offsets.len() - 1
    }

    fn asbd(&self) -> [u8; 40] {
        let mut b = [0; 40];
        b[0..8].copy_from_slice(&f64::from(self.sample_rate()).to_le_bytes());
        b[8..12].copy_from_slice(&MP3_FORMAT.to_le_bytes());
        // Packet byte sizes can vary even at a constant bitrate because
        // Layer III uses padding to achieve the configured sample rate.
        b[20..24].copy_from_slice(&self.frames_per_packet().to_le_bytes());
        b[28..32].copy_from_slice(&self.channels().to_le_bytes());
        b
    }

    pub(super) fn property(&self, id: u32) -> Option<Vec<u8>> {
        let coded_frames = self.count() as i64 * i64::from(self.frames_per_packet);
        Some(match &id.to_be_bytes() {
            b"ffmt" => MP3_FILE_TYPE.to_le_bytes().to_vec(),
            b"dfmt" => self.asbd().to_vec(),
            b"flst" => {
                let mut value = vec![0; 48];
                value[..40].copy_from_slice(&self.asbd());
                let tag = self.layout_tag.unwrap_or((0xffff << 16) | self.channels());
                value[40..44].copy_from_slice(&tag.to_le_bytes());
                value
            }
            b"pkub" => self.theoretical_max_packet.to_le_bytes().to_vec(),
            b"psze" => self.max_packet.to_le_bytes().to_vec(),
            b"bcnt" => u64::from(self.offsets[self.count()] - self.offsets[0])
                .to_le_bytes()
                .to_vec(),
            b"pcnt" => (self.count() as u64).to_le_bytes().to_vec(),
            b"doff" => i64::from(self.offsets[0]).to_le_bytes().to_vec(),
            b"pnfo" => {
                // Raw packet timeline: no gapless encoder-delay interpretation
                // is applied by this reader or included in the packet count.
                let mut value = vec![0; 16];
                value[..8].copy_from_slice(&coded_frames.to_le_bytes());
                value
            }
            b"edur" => (coded_frames as f64 / f64::from(self.sample_rate()))
                .to_le_bytes()
                .to_vec(),
            b"brat" => self.bitrate_bps().to_le_bytes().to_vec(),
            b"cmap" => {
                let mut value = vec![0; 12];
                value[..4].copy_from_slice(&self.layout_tag?.to_le_bytes());
                value
            }
            // No magic cookie is required for raw Layer III.
            _ => return None,
        })
    }

    pub(super) fn read_packets(
        &self,
        start: i64,
        wanted: u32,
        byte_cap: u32,
    ) -> Result<PacketRead<'_>, Mp3Error> {
        let start = usize::try_from(start).map_err(|_| Mp3Error::InvalidPacketOffset)?;
        if start > self.count() {
            return Err(Mp3Error::InvalidPacketOffset);
        }
        let offset = self.offsets[start];
        let available = (self.count() - start).min(wanted as usize);
        let mut descriptions = Vec::new();
        for packet in start..start + available {
            let next = self.offsets[packet + 1];
            if next - offset > byte_cap {
                break;
            }
            let current = self.offsets[packet];
            let mut description = [0; 16];
            description[..8].copy_from_slice(&i64::from(current - offset).to_le_bytes());
            // With fixed sample frames per packet, mVariableFramesInPacket is 0.
            description[12..].copy_from_slice(&(next - current).to_le_bytes());
            descriptions.push(description);
        }
        let end = start + descriptions.len();
        Ok(PacketRead {
            bytes: &self.source[offset as usize..self.offsets[end] as usize],
            eof: end == self.count() && descriptions.len() < wanted as usize,
            descriptions,
        })
    }
}

struct Header {
    byte_len: u32,
    sample_rate: u32,
    frames_per_packet: u32,
    channels: u32,
    mode: u32,
    bitrate_kbps: u32,
    theoretical_max_packet: u32,
}

impl Header {
    fn parse(tail: &[u8]) -> Result<Self, Mp3Error> {
        let data = tail.first_chunk::<4>().ok_or(Mp3Error::InvalidFile)?;
        let word = u32::from_be_bytes(*data);
        if word >> 21 != 0x7ff {
            return Err(Mp3Error::InvalidFile);
        }
        let version = (word >> 19) & 3;
        let sample_idx = ((word >> 10) & 3) as usize;
        let bitrate_idx = ((word >> 12) & 15) as usize;
        if version == 1 || sample_idx == 3 || bitrate_idx == 15 || (word & 3) == 2 {
            return Err(Mp3Error::InvalidFile);
        }
        // Layer III only. Free-format uses bitrate index 0 and requires a
        // different frame discovery algorithm; do not guess packet sizes.
        if (word >> 17) & 3 != 1 || bitrate_idx == 0 {
            return Err(Mp3Error::Unsupported);
        }
        const MPEG1: [u32; 15] = [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ];
        const LOW: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
        let (divisor, bitrate_table, frames) = match version {
            3 => (1, MPEG1, 1152),
            2 => (2, LOW, 576),
            0 => (4, LOW, 576),
            _ => return Err(Mp3Error::InvalidFile),
        };
        let sample_rate = [44_100, 48_000, 32_000][sample_idx] / divisor;
        let bitrate_kbps = bitrate_table[bitrate_idx];
        let factor = frames * 125; // samples/packet × (1000 bits/kilobit ÷ 8)
        let byte_len = factor * bitrate_kbps / sample_rate + ((word >> 9) & 1);
        let mode = (word >> 6) & 3;
        let channels = if mode == 3 { 1 } else { 2 };
        let side_info = match (version, channels) {
            (3, 1) => 17,
            (3, _) => 32,
            (_, 1) => 9,
            _ => 17,
        };
        let crc_size = if (word >> 16) & 1 == 0 { 2 } else { 0 };
        if byte_len < 4 + crc_size + side_info {
            return Err(Mp3Error::InvalidFile);
        }
        Ok(Self {
            byte_len,
            sample_rate,
            frames_per_packet: frames,
            channels,
            mode,
            bitrate_kbps,
            theoretical_max_packet: factor * bitrate_table[14] / sample_rate + 1,
        })
    }
}

fn skip_id3v2(data: &[u8]) -> Result<usize, Mp3Error> {
    if !data.starts_with(b"ID3") {
        return Ok(0);
    }
    let head = data.get(..10).ok_or(Mp3Error::InvalidFile)?;
    let allowed_flags = match head[3] {
        2 => 0xc0,
        3 => 0xe0,
        4 => 0xf0,
        _ => return Err(Mp3Error::Unsupported),
    };
    if head[4] == 0xff || head[5] & !allowed_flags != 0 || head[6..10].iter().any(|b| b & 128 != 0)
    {
        return Err(Mp3Error::InvalidFile);
    }
    let tag_bytes = head[6..10]
        .iter()
        .fold(0usize, |n, &v| (n << 7) | usize::from(v));
    let offset = 10 + tag_bytes;
    if head[3] == 4 && head[5] & 16 != 0 {
        let footer = data.get(offset..offset + 10).ok_or(Mp3Error::InvalidFile)?;
        if !footer.starts_with(b"3DI") || footer[3..] != head[3..] {
            return Err(Mp3Error::InvalidFile);
        }
        Ok(offset + 10)
    } else if offset <= data.len() {
        Ok(offset)
    } else {
        Err(Mp3Error::InvalidFile)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(header: [u8; 4], bytes: usize) -> Vec<u8> {
        let mut frame = vec![0; bytes];
        frame[..4].copy_from_slice(&header);
        frame
    }

    fn key(value: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*value)
    }

    fn u32_at(p: &[u8], offset: usize) -> u32 {
        u32::from_le_bytes(p[offset..offset + 4].try_into().unwrap())
    }

    fn u64_at(p: &[u8], offset: usize) -> u64 {
        u64::from_le_bytes(p[offset..offset + 8].try_into().unwrap())
    }

    const HD_128: [u8; 4] = [0xff, 0xfb, 0x90, 0x40]; // MPEG 1, 44.1 kHz, joint stereo

    #[test]
    fn audio_file_mp3_metadata_tracks_derived_frame_counts_and_darwin_layouts() {
        let mut bytes = b"ID3\x04\x00\x10\x00\x00\x00\x00".to_vec();
        bytes.extend_from_slice(b"3DI\x04\x00\x10\x00\x00\x00\x00");
        bytes.extend(frame(HD_128, 417));
        bytes.extend(frame([0xff, 0xfb, 0xb2, 0x40], 627)); // 192 kb/s, padded
        let mut id3v1 = [0; 128];
        id3v1[..3].copy_from_slice(b"TAG");
        bytes.extend_from_slice(&id3v1);
        let file = Mp3File::parse(bytes).unwrap();
        let prop = |name| file.property(key(name)).unwrap();
        let formats = prop(b"flst");
        assert_eq!(formats.len(), 48);
        assert_eq!(f64::from_bits(u64_at(&formats, 0)), 44_100.);
        assert_eq!(u32_at(&formats, 8), key(b".mp3"));
        assert_eq!(u32_at(&formats, 16), 0);
        assert_eq!(u32_at(&formats, 20), 1152);
        assert_eq!(u32_at(&formats, 28), 2);
        assert_eq!(u32_at(&formats, 40), (101 << 16) | 2);
        assert_eq!(prop(b"dfmt"), formats[..40]);
        assert_eq!(prop(b"ffmt"), key(b"MPG3").to_le_bytes());
        assert_eq!(u32_at(&prop(b"pkub"), 0), 1045);
        assert_eq!(u32_at(&prop(b"psze"), 0), 627);
        assert_eq!(u64_at(&prop(b"bcnt"), 0), 1044);
        assert_eq!(u64_at(&prop(b"pcnt"), 0), 2);
        assert_eq!(u64_at(&prop(b"doff"), 0), 20);
        assert_eq!(prop(b"pnfo"), [2304i64.to_le_bytes(), [0; 8]].concat());
        assert!((f64::from_bits(u64_at(&prop(b"edur"), 0)) - 2304. / 44100.).abs() < 1e-12);
        assert_eq!(prop(b"cmap").len(), 12);
        assert!(file.property(key(b"mgic")).is_none());
        assert!(file.property(key(b"xxxx")).is_none());
    }

    #[test]
    fn audio_file_mp3_reads_whole_packets_and_reports_eof_not_capacity() {
        let second = frame([0xff, 0xfb, 0x92, 0x40], 418);
        let third = frame([0xff, 0xfb, 0x92, 0x40], 418);
        let mut fixture = frame(HD_128, 417);
        fixture.extend_from_slice(&second);
        fixture.extend_from_slice(&third);
        let file = Mp3File::parse(fixture).unwrap();

        let read = file.read_packets(1, 5, 835).unwrap();
        assert_eq!(read.bytes, second);
        assert!(!read.eof);
        assert_eq!(read.descriptions.len(), 1);
        assert_eq!(u64_at(&read.descriptions[0], 0), 0);
        assert_eq!(u32_at(&read.descriptions[0], 8), 0);
        assert_eq!(u32_at(&read.descriptions[0], 12), 418);

        let read = file.read_packets(1, 5, 836).unwrap();
        assert_eq!(read.bytes, [second, third].concat());
        assert!(read.eof);
        assert_eq!(read.descriptions.len(), 2);
        assert_eq!(u64_at(&read.descriptions[1], 0), 418);
        assert_eq!(u32_at(&read.descriptions[1], 12), 418);

        let read = file.read_packets(0, 1, 416).unwrap();
        assert!(read.bytes.is_empty() && read.descriptions.is_empty() && !read.eof);
        let read = file.read_packets(3, 1, 1).unwrap();
        assert!(read.bytes.is_empty() && read.descriptions.is_empty() && read.eof);
        assert!(!file.read_packets(3, 0, 0).unwrap().eof);
        for invalid in [-1, 4, i64::MAX] {
            assert!(matches!(
                file.read_packets(invalid, 1, 418),
                Err(Mp3Error::InvalidPacketOffset)
            ));
        }
    }

    #[test]
    fn audio_file_mp3_accepts_lower_rate_mono_but_rejects_bad_boundaries() {
        let file = Mp3File::parse(frame([0xff, 0xf3, 0x80, 0xc0], 208)).unwrap();
        let stream = file.property(key(b"dfmt")).unwrap();
        assert_eq!(f64::from_bits(u64_at(&stream, 0)), 22_050.);
        assert_eq!(u32_at(&stream, 20), 576);
        assert_eq!(u32_at(&stream, 28), 1);
        assert_eq!(
            u32_at(&file.property(key(b"cmap")).unwrap(), 0),
            (100 << 16) | 1
        );
        let file = Mp3File::parse(frame([0xff, 0xe3, 0x88, 0xc0], 576)).unwrap();
        assert_eq!(
            f64::from_bits(u64_at(&file.property(key(b"dfmt")).unwrap(), 0)),
            8_000.
        );
        assert_eq!(u32_at(&file.property(key(b"psze")).unwrap(), 0), 576);

        for bad in [
            vec![],
            b"ID3\x04\x00\x10\x80\x00\x00\x00".to_vec(), // illegal synchsafe size
            b"ID3\x04\x00\x10\x00\x00\x00\x00".to_vec(), // missing footer
            frame(HD_128, 416),                          // partial packet
            [frame(HD_128, 417), vec![0xff, 0xfb]].concat(), // partial next header
            [vec![1, 2, 3], frame(HD_128, 417)].concat(), // no unbounded sync scan
        ] {
            assert!(matches!(Mp3File::parse(bad), Err(Mp3Error::InvalidFile)));
        }
        let mixed_hz = [frame(HD_128, 417), frame([0xff, 0xfb, 0x94, 0x40], 384)].concat();
        assert!(matches!(
            Mp3File::parse(mixed_hz),
            Err(Mp3Error::Unsupported)
        ));
        assert!(matches!(
            Mp3File::parse(frame([0xff, 0xfb, 0, 0], 417)),
            Err(Mp3Error::Unsupported)
        ));
        assert!(matches!(
            Mp3File::parse(vec![0; MAX_SOURCE_BYTES + 1]),
            Err(Mp3Error::Limit)
        ));
    }
}
