//! Software decoding for platforms without a system MPEG Layer III codec.
//!
//! MPEG Layer III frames decode through minimp3 and Ogg Vorbis streams decode
//! through lewton, both into interleaved Float32 PCM in the caller's
//! `PcmFormat`. The container is detected from the first packet, so the caller
//! never chooses a decoder. No device, resampler, file or guest pointer is
//! touched.

use crate::audio_mp3::{packet_frames, Mp3DecodeError};
use crate::audio_output::PcmFormat;
use std::{
    collections::VecDeque,
    io::{self, Cursor, Read},
};

/// Matches the Windows decoder's per-operation PCM ceiling.
const MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// A buffered Ogg stream is bounded like any other decoder input.
const MAX_OGG_BYTES: usize = 8 * 1024 * 1024;
/// Whole-stream Vorbis output is bounded well above one MPEG frame.
const MAX_OGG_PCM_BYTES: usize = 8 * 1024 * 1024;
/// Vorbis is decoded whole, so retry only after substantial new input.
const OGG_RETRY_BYTES: usize = 64 * 1024;
const OGG_MAGIC: &[u8; 4] = b"OggS";
const MAX_DRAIN_FRAMES: usize = 64;

pub struct Decoder {
    format: PcmFormat,
    container: Container,
}

enum Container {
    Undetected,
    Mp3(Mp3),
    Ogg(Ogg),
}

impl Decoder {
    /// Accept the requested PCM shape without knowing the container yet: the
    /// first packet decides, and a frame that disagrees is rejected then.
    pub fn new(format: PcmFormat) -> Result<Self, Mp3DecodeError> {
        Ok(Self {
            format,
            container: Container::Undetected,
        })
    }

    /// One guest packet. Empty output means more input is needed.
    pub fn push(&mut self, packet: &[u8]) -> Result<Vec<f32>, Mp3DecodeError> {
        if matches!(self.container, Container::Undetected) {
            self.container = if packet.starts_with(OGG_MAGIC) {
                Container::Ogg(Ogg::default())
            } else {
                Container::Mp3(Mp3::new())
            };
        }
        match &mut self.container {
            Container::Mp3(mp3) => mp3.push(packet, self.format),
            Container::Ogg(ogg) => ogg.push(packet, self.format),
            Container::Undetected => Ok(Vec::new()),
        }
    }

    /// End of input: drain what the codec still holds, or report a truncated
    /// buffered stream rather than pretending it produced audio.
    pub fn finish(&mut self) -> Result<Vec<f32>, Mp3DecodeError> {
        match &mut self.container {
            Container::Mp3(mp3) => mp3.finish(self.format),
            Container::Ogg(ogg) => ogg.finish(self.format),
            Container::Undetected => Ok(Vec::new()),
        }
    }

    pub fn reset(&mut self) -> Result<(), Mp3DecodeError> {
        match &mut self.container {
            Container::Mp3(mp3) => mp3.reset(),
            Container::Ogg(ogg) => {
                *ogg = Ogg::default();
                Ok(())
            }
            Container::Undetected => Ok(()),
        }
    }
}

/// MPEG Layer III through minimp3, fed one complete frame per packet.
struct Mp3 {
    stream: minimp3::Decoder<Packets>,
    ended: bool,
}

impl Mp3 {
    fn new() -> Self {
        Self {
            stream: minimp3::Decoder::new(Packets::default()),
            ended: false,
        }
    }

    fn push(&mut self, packet: &[u8], format: PcmFormat) -> Result<Vec<f32>, Mp3DecodeError> {
        if self.ended {
            return Err(Mp3DecodeError::Ended);
        }
        // Structural frame validation stays identical to the Windows path.
        packet_frames(packet, format)?;
        self.stream.reader_mut().push(packet);
        self.decode_one(format)
    }

    fn decode_one(&mut self, format: PcmFormat) -> Result<Vec<f32>, Mp3DecodeError> {
        match self.stream.next_frame() {
            Ok(frame) => pcm(&frame.data, frame.sample_rate, frame.channels, format),
            // The packet queue is the only reader: empty means no frame yet.
            Err(minimp3::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                Ok(Vec::new())
            }
            Err(minimp3::Error::Eof) => Ok(Vec::new()),
            Err(minimp3::Error::InsufficientData | minimp3::Error::SkippedData) => Ok(Vec::new()),
            Err(minimp3::Error::Io(_)) => Err(Mp3DecodeError::InvalidPacket),
        }
    }

    fn finish(&mut self, format: PcmFormat) -> Result<Vec<f32>, Mp3DecodeError> {
        if self.ended {
            return Ok(Vec::new());
        }
        self.ended = true;
        self.stream.reader_mut().ended = true;
        let mut output = Vec::new();
        for _ in 0..MAX_DRAIN_FRAMES {
            match self.stream.next_frame() {
                Ok(frame) => {
                    let more = pcm(&frame.data, frame.sample_rate, frame.channels, format)?;
                    if output.len().saturating_add(more.len()) * 4 > MAX_OUTPUT_BYTES {
                        return Err(Mp3DecodeError::OutputLimit);
                    }
                    output.extend(more);
                }
                Err(minimp3::Error::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(output)
                }
                Err(_) => return Ok(output),
            }
        }
        Ok(output)
    }

    fn reset(&mut self) -> Result<(), Mp3DecodeError> {
        self.stream = minimp3::Decoder::new(Packets::default());
        self.ended = false;
        Ok(())
    }
}

/// The byte feed for minimp3, which pulls from a reader instead of packets.
#[derive(Default)]
struct Packets {
    pending: VecDeque<u8>,
    ended: bool,
}

impl Packets {
    fn push(&mut self, packet: &[u8]) {
        self.pending.extend(packet.iter().copied());
    }
}

impl Read for Packets {
    /// A would-block error is the honest answer while input is outstanding:
    /// it stops the codec without consuming decoder state, and returning zero
    /// bytes is reserved for a real end of stream.
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pending.is_empty() {
            return if self.ended {
                Ok(0)
            } else {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            };
        }
        let taken = out.len().min(self.pending.len());
        for (slot, byte) in out.iter_mut().zip(self.pending.drain(..taken)) {
            *slot = byte;
        }
        Ok(taken)
    }
}

/// Ogg Vorbis through lewton, buffered because the decoder needs the whole
/// stream: pages are self-describing but the header set must be complete
/// before any audio packet can be decoded.
#[derive(Default)]
struct Ogg {
    bytes: Vec<u8>,
    emitted: bool,
    attempted: usize,
}

impl Ogg {
    fn push(&mut self, packet: &[u8], format: PcmFormat) -> Result<Vec<f32>, Mp3DecodeError> {
        if self.emitted {
            // The complete stream already produced its PCM exactly once.
            return Ok(Vec::new());
        }
        if self.bytes.len().saturating_add(packet.len()) > MAX_OGG_BYTES {
            return Err(Mp3DecodeError::OutputLimit);
        }
        self.bytes.extend_from_slice(packet);
        if self.attempted != 0 && self.bytes.len().saturating_sub(self.attempted) < OGG_RETRY_BYTES
        {
            return Ok(Vec::new());
        }
        self.attempt(format)
    }

    fn finish(&mut self, format: PcmFormat) -> Result<Vec<f32>, Mp3DecodeError> {
        if self.emitted {
            return Ok(Vec::new());
        }
        self.attempted = self.bytes.len();
        let pcm = decode_vorbis(&self.bytes, format)?;
        self.emitted = true;
        Ok(pcm)
    }

    fn attempt(&mut self, format: PcmFormat) -> Result<Vec<f32>, Mp3DecodeError> {
        self.attempted = self.bytes.len();
        match decode_vorbis(&self.bytes, format) {
            // A stream that decoded completely is the whole audio.
            Ok(pcm) if !pcm.is_empty() => {
                self.emitted = true;
                Ok(pcm)
            }
            // Truncated or still arriving; keep buffering and try again later.
            Ok(_) | Err(_) => Ok(Vec::new()),
        }
    }
}

fn decode_vorbis(bytes: &[u8], format: PcmFormat) -> Result<Vec<f32>, Mp3DecodeError> {
    let mut reader = lewton::inside_ogg::OggStreamReader::new(Cursor::new(bytes))
        .map_err(|_| Mp3DecodeError::InvalidPacket)?;
    let rate = reader.ident_hdr.audio_sample_rate;
    let channels = reader.ident_hdr.audio_channels;
    // The sink and every other AudioQueue consumer expect the guest's ASBD,
    // so a stream with a different shape is refused, not silently retuned.
    if rate != format.sample_rate() || u32::from(channels) != u32::from(format.channels()) {
        return Err(Mp3DecodeError::UnsupportedFormat);
    }
    let mut pcm = Vec::new();
    loop {
        match reader.read_dec_packet_itl() {
            Ok(Some(packet)) => {
                if pcm.len().saturating_add(packet.len()) * 4 > MAX_OGG_PCM_BYTES {
                    return Err(Mp3DecodeError::OutputLimit);
                }
                pcm.extend(packet.iter().map(|&sample| f32::from(sample) / 32768.0));
            }
            Ok(None) => return Ok(pcm),
            Err(_) => return Err(Mp3DecodeError::InvalidPacket),
        }
    }
}

/// Convert decoded 16-bit samples, refusing a frame that does not match the
/// configured stream instead of mislabelling its rate or channels.
fn pcm(
    samples: &[i16],
    rate: i32,
    channels: usize,
    format: PcmFormat,
) -> Result<Vec<f32>, Mp3DecodeError> {
    let Ok(rate) = u32::try_from(rate) else {
        return Err(Mp3DecodeError::UnsupportedFormat);
    };
    if rate != format.sample_rate() || channels != usize::from(format.channels()) {
        return Err(Mp3DecodeError::UnsupportedFormat);
    }
    if samples.len().saturating_mul(4) > MAX_OUTPUT_BYTES {
        return Err(Mp3DecodeError::OutputLimit);
    }
    Ok(samples
        .iter()
        .map(|&sample| f32::from(sample) / 32768.0)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real encoder's output, embedded so the test needs no asset and no
    /// device: 120 ms of a 440 Hz sine, mono, 44.1 kHz, libvorbis q0.
    const OGG_SINE: &str = "4f676753000200000000000000004dcbbf6d00000000acf349db011e01766f72626973000000000144ac00000000000080bb000000000000b8014f676753000000000000000000004dcbbf6d010000009fa3ab500f40ffffffffffffffffffffffffff3203766f726269730d0000004c61766636332e31362e313030010000001f000000656e636f6465723d4c61766336332e32342e313030206c6962766f726269730105766f726269731f424356010000010018635429469952d24a8919739431469962924a89a5841642489d731453a939d79c6bacb9b52084101a5350290599528e526919639029059952104b492574123a279d63105b49c1d6986b8b41b61c840d9a524c29c494528a420819538c29c594524a420725740e3ae61c538e4a2841b89c73abb59696638ba974924ae724644c42482985924a07a5534e42483596d652291d7352526a41e820841042b620840d82d0905500000100c040101ab20a00500000108aa1188a028486ac020032000004a0288ee2288e233992634916101ab20a00000200100000c07014499114c9b1244bd22c4bd34451557dd5365555f6755dd7755dd77520346415000001004048a799a51a20c20c6418080d590500200000004628c210034243560100000100006228398826b4e67c738e836639682ac5e6747022d5e6496e2ae6e69c73ce39279b73c638e79c738a7266316826b4e69c73128366296826b4e69c739ec4e6416baab4e69c73c639a783714618e79c739ab4e6416a36d6e69c7316b4a6396a2ec5e69c7322e5e6496d2ed5e69c73ce39e79c73ce39e79c73aa17a773704e38e79c73a2f6e65a6e4217e79c733e19a77b734238e79c73ce39e79c73ce39e79c7382d0905500001000004118368671a720489fa38118458869c8a407dda3c324680c720aa947a3a39152ea209454c649299d20346415000008000021841452482185145248218514528821861862c829a79c820a2aa9a4a28a32ca2cb3cc32cb2cb3cc32ebb0b3ce3aec30c410430cadb4124b4db5d55863adb9e79c6b0ed25a69adb5d64a29a594524a29080d59050080000010081964904146218514528821a69c72ca29a8a0024243560100800000020000003cc97344477444477444477444477444c7733c47944449944449b44ccbd44c4f1555d5955d5bd665ddf66d611776ddf775dff775e3d785615996655996655996655996655996655982d09055000008000080104208218514524821a51863cc31e7a0935042203464150000080020000000c0511cc57124477224c9922c4993344bb33ccdd33c4df44451144dd35445577445ddb445d9944dd7744dd9745559b55d59b66dd9d66d5f966ddff77ddff77ddff77ddff77ddff7751d080d590500480000e8488ea4488aa4488ee338922401a121ab00001900000100288aa3388ee34892244996a4499ee559a2666aa6677aaaa802a121ab0000400000010000000000289ae229a6e229a2e239a2234aa2655aa2a66aae289bb2ebbaaeebbaaeebbaaeebbaaeebbaaeebbaaeebbaaeebbaaeebbaaeebbaaeebbaaeebba2e101ab20a00900000d0911cc9911c49911449911cc90142435601003200000200700cc79014c9b12c4bd33ccdd33c4df4444ff44c4f155dd10542435601008000000200000000003024c3522c4773344994544bb5544db5544b15554f555555555555555555555555555555555555555555555555555555555555555555354dd3344d2034642500000400c0628dc1e520212525e5de10c210939e312621b55e21049192de310615839e32a20c72de42e310831e080d59110044010000c620c71073c83947a9931239e7a874941ae71ca58e526729c59862cd2895d852ac8d738e5247ada394622c2d7694528da9c6020000021c0000022c84424356040051000084314829a414628c39a79c438c29e798738631e61c738e39e7a074522ae79c744e4ac418738e39a79c73523a2795734e4a27a100008000070080000ba1d0901501409c008041923c4ff2345194344f144553745d51345dd7f23cd5f44c53553dd1545553556dd9545559963ccf343dd35455cf3455d5545559365555964555d56dd37575db7455dd966ddbf75d5b167651556ddd545ddb3755d7f65dd9f67d59d67563f23c55f54cd3753dd37465d5756d5b755d5df74c53964dd79565d3756ddb95655d7765d9f735d3745dd35565d9745dd9766557b75d59f67dd37585df95655f57655918765df7855bd795e5745ddd576557375659f67d5bd785e1d67561993c4f553dd3745dcf345d57755d5f575dd7d635d39465d3756dd9545d597665d9f75d57d675cf3465d9745ddb365d57965d59f67d579675dd745d5f576559f85557f67559d795e1d66de1375dd7f75559f685579675e1d67561b9755d183e55f57d537685e17465dfd785df596e5d3896d1757d61956de1586559397ee15896ddf79565745d5f586dd918565916865ff89de5f67de378755d196edde7ccbaef0cc7efa4fbcad3d56d63997ddd59665f778ee1183abff0e3a9aaaf9bae2b0ca72c0bbfedebc6b3fbbeb28caeebfbaa2c0bbf2adbc2b1ebbef3fcbeb02ca3ecfac26acbc2b0dab631dcbe6e2cbf701ccb6bebca31ebbe51b6757c5f780ac3f374755d79665dc7f67574e347387eca000080010700800013ca40a1212b02803801008f2489a26459a2285996288aa6e8baa268baaea469a6a9699e695a9a679aa669aab2299aae2c699a695a9e669a9aa799a6689aae6b9aa6ac8aa629cba66acab2699ab2ecbab26dbbae6cdba269cab2699ab26c9aa62cbbb2abdbaeeceabaa459a6a9799e696a9e679aa66acab2699aaeab799e6a7a9e68aa9e28aaaa6aaaaaadaaaa2c5b9e679a9ae8a9a6278aaa6aaaa6ad9aaa2acba6aadab269aab66caaaa6dbbaaecfab26debba69aab26daaa62d9baa6adbaeeceab22cdbba2f699a696a9e679a9ae799a6699ab26c9aaa2b5b9ea79a9e28aaaae689a66aaaaa2c9ba6aaca96e799aa278aaaea899e6b9aaa2acba66adaaa699ab66caaaa2d9ba62acbae6dfbbeebcab26eaaaa6c9baa6aeba66acab26ccbbeefcaaaee8aa629cba6aadab269aab22ddbb2efcbb2acfba269cab269aab26daaaa2ecbb26d1bb36cfbba689ab26daaa62d9baa2adbb22dfbba2cdbbaefcaae6fabaaacebb22dfbbaeefaae70ebba30bcb26cfbaaacfaba2bdbba6feb32dbf67d44d3946553356ddb5455597665d9f665dbf67dd1346d5b55555b364dd5b66559f67d59b66d61344dd9365555d64dd5b46d59966d61b665e17665d9b7655bf675d795755fd77de3d765dde6bab2edcbb2adfbaaabfab6eefbc270ebaef00a0000187000000830a10c141ab21200880200008c618c31088d52ce3907a151ca39e72064ce41082195cc39082194923907a1949432e72094925208a194945a0b219494526b0500001438000004d8a029b13840a1212b018054000083e35896e799a26adab263499e278aaaa9aab6ed4896e789a269aaaa6d5b9e278aa6a9aaaeebeb9ae789a269aaaaebeaba689aa6a9aaaeebbaba2e9aa2a9aaaaebbab2ae9ba6aaaaae2bbbb2eceba6aaaaaaebcaae2cfbc2aabaae2bcbb26debc2b0aaaeebcab26cdbb66fdcbaaeebbeeffbc291adebba2efcc2310c470100e0090e00400536ac8e705234165868c84a002003008030062183104206218490524a21a59412000030e0000010604219283464450010270000184329a494524a29a594524a29a594524a29a594524a29a594524a29a594524829a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524aa9a494524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a2995524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594524a29a594520a00908a7000907a30a10c141ab21200480500008c514a29c69c831031e61863d049282962cc39c61c949252e51c841052692db7ca390821a4d4526d9973525a8b31e61833e7a4a4145bcd398752528bb1e69a6beea4b4566bae35e75a5aab35d79c73cdb9b4166bae39d79c73cb31d79c73ce39e71873ce39e79c73ce0500e0343800801ed8b03ac249d15860a1212b01805400000219a51873ce39e810528c39e71c841022851873ce390821548c39e71c741042a81873cc390821849039e71c8410420821730e3ae820841042071d84104208a194ce41082184104a2821841042082184103a08218410420821841042082184524a082184104209a1945000006081030040800dab239c148d05161ab21200000200801c96a052ce84418e418f0d41ca51330d424c39d199624e6a3315539039109d7412196a41d95e320b000080200020c00410182028f84208883100004188cc10098555b0c0a00c1a1ce601c003448444009098a048bbb8802e035cd0c55d074208421082581c4001093838e18627def0841b9ca05354ea2000000000000c00e00100e0a00022229aabb0b8c0c8d0d8e0e8f00800000000001600f80000383e808888e62a2c2e30323436383a3c02000000000000000080808000000000004000000080804f6767530004ac140000000000004dcbbf6d0200000034f3ea3807182c1e1f1f276074e1e5b7fef5bf9c40f07a2bafd85e7c313e1a8d06ba2e01da795e83bbe475c402e7a40a20210a0000000000000008dc1300c9f1bfffd72c7b584e35d5076c7b7dbd18001e7a3e95bb94f6b0094e6e15b01ac0ef5f0a0000000000000000a86f33001e7a3ed5bb9479b30d4e6e5570520000000000000000e80d0000c0e39f26001e7a3e95bb94f6b01b9cdc28382900000000000000009c370000a8c6b700001e7a3ead9bd4b9d80be649cbcd490100201400000000a009c0eddc1d44ce7bc2172b0074288004ded87d85fbd377061ce004c6b0673a1e1e8f9124518502e0fb7834dd3f56f57668bd796bc5e74dd6ece7add7f52d656dfdbcc95af1f3565bb75fdf96f5dd5bcadafa79f3d68b9fb7dabafd9ad2ebbc7a6dbbd326ce800068004802f0001a0026";

    fn authored_ogg() -> Vec<u8> {
        assert_eq!(OGG_SINE.len() % 2, 0);
        (0..OGG_SINE.len() / 2)
            .map(|i| u8::from_str_radix(&OGG_SINE[i * 2..i * 2 + 2], 16).expect("hex fixture"))
            .collect()
    }

    #[test]
    fn authored_ogg_vorbis_decodes_to_nonzero_pcm_without_device() {
        let bytes = authored_ogg();
        assert!(bytes.starts_with(OGG_MAGIC));
        let format = PcmFormat::new(44_100, 1).unwrap();
        let mut decoder = Decoder::new(format).unwrap();
        let samples = decoder.push(&bytes).unwrap();
        assert!(!samples.is_empty());
        assert!(samples
            .iter()
            .all(|x| x.is_finite() && (-1.0..=1.0).contains(x)));
        assert!(
            samples.iter().any(|&x| x != 0.0),
            "real Vorbis decoder returned no signal"
        );
        // The whole stream was consumed once; later pushes must not repeat it.
        assert!(decoder.push(&bytes).unwrap().is_empty());
        assert!(decoder.finish().unwrap().is_empty());
    }

    #[test]
    fn truncated_ogg_waits_for_more_input_and_reports_on_finish() {
        let bytes = authored_ogg();
        let format = PcmFormat::new(44_100, 1).unwrap();
        let mut decoder = Decoder::new(format).unwrap();
        assert!(decoder.push(&bytes[..64]).unwrap().is_empty());
        assert!(
            decoder.finish().is_err(),
            "an incomplete stream must not claim decoded audio"
        );
    }

    #[test]
    fn vorbis_stream_at_another_rate_is_refused() {
        let bytes = authored_ogg();
        let format = PcmFormat::new(48_000, 1).unwrap();
        let mut decoder = Decoder::new(format).unwrap();
        assert!(decoder.push(&bytes).unwrap().is_empty());
        assert_eq!(
            decoder.finish(),
            Err(Mp3DecodeError::UnsupportedFormat),
            "a 44.1 kHz stream must not be relabelled as 48 kHz"
        );
    }

    #[test]
    fn malformed_packet_stays_a_bounded_software_error() {
        let format = PcmFormat::new(44_100, 2).unwrap();
        let mut decoder = Decoder::new(format).unwrap();
        assert_eq!(
            decoder.push(&[0; 8]),
            Err(Mp3DecodeError::InvalidPacket),
            "a packet that is not one complete frame is refused"
        );
    }
}
