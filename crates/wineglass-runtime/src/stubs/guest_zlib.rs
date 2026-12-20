//! Memory-safe guest-side zlib ABI bridge. Host codec state lives only in
//! zlib-rs; guest state fields contain bounded opaque guest addresses.
use super::{stub_handler, GuestMemory, StubOutcome, StubRegistry};
use flate2::Crc;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use zlib_rs::{Inflate as Decompress, InflateError, InflateFlush as FlushDecompress, Status};

const OK: i32 = 0;
const STREAM_END: i32 = 1;
const NEED_DICT: i32 = 2;
const STREAM_ERROR: i32 = -2;
const DATA_ERROR: i32 = -3;
const MEM_ERROR: i32 = -4;
const BUF_ERROR: i32 = -5;
const VERSION_ERROR: i32 = -6;

const STREAM_BYTES: usize = 112;
const MAX_STREAMS: usize = 64;
const CHUNK: u64 = 4 * 1024 * 1024;
const ARENA_BYTES: u64 = 4096;
const MSG_OFFSET: u64 = 96;
const STATE_OFFSET: u64 = 256;
// zlib's compatibility check uses the leading major digit. The suffix names
// this implementation, not a purported native zlib release.
const VERSION: &[u8] = b"1-wineglass (flate2 1.1.11, zlib-rs)\0";
const DATA_MESSAGE: &[u8] = b"invalid compressed data\0";

fn rc(n: i32) -> StubOutcome {
    StubOutcome::Return(n as u32 as u64)
}

struct GuestStream([u8; STREAM_BYTES]);

impl GuestStream {
    fn read(mem: &GuestMemory, addr: u64) -> Option<Self> {
        if addr == 0 {
            return None;
        }
        let bytes = mem.read_bytes(addr, STREAM_BYTES).ok()?;
        Some(Self(bytes.try_into().ok()?))
    }

    fn long(&self, at: usize) -> u64 {
        u64::from_le_bytes(self.0[at..at + 8].try_into().unwrap())
    }

    fn int(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.0[at..at + 4].try_into().unwrap())
    }

    fn set_long(&mut self, at: usize, n: u64) {
        self.0[at..at + 8].copy_from_slice(&n.to_le_bytes());
    }

    fn set_int(&mut self, at: usize, n: u32) {
        self.0[at..at + 4].copy_from_slice(&n.to_le_bytes());
    }

    fn advance(&mut self, next: usize, avail: usize, total: usize, amount: u64) {
        if amount != 0 {
            self.set_long(next, self.long(next) + amount);
            self.set_int(avail, self.int(avail) - amount as u32);
            self.set_long(total, self.long(total).wrapping_add(amount));
        }
    }

    fn write(&self, mem: &mut GuestMemory, addr: u64) -> bool {
        mem.write_bytes(addr, &self.0).is_ok()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Wrapper {
    Raw,
    Zlib,
    Gzip,
    Auto,
}

fn wrapper(bits: i32) -> Option<(Wrapper, u8)> {
    match bits {
        -15..=-9 => Some((Wrapper::Raw, (-bits) as u8)),
        0 => Some((Wrapper::Zlib, 15)),
        9..=15 => Some((Wrapper::Zlib, bits as u8)),
        25..=31 => Some((Wrapper::Gzip, (bits - 16) as u8)),
        41..=47 => Some((Wrapper::Auto, (bits - 32) as u8)),
        // flate2's backend only exposes windows from 9 through 15.
        _ => None,
    }
}

fn backend(kind: Wrapper, bits: u8) -> Option<Decompress> {
    match kind {
        Wrapper::Raw => Some(Decompress::new(false, bits)),
        Wrapper::Zlib => Some(Decompress::new(true, bits)),
        Wrapper::Gzip => Some(Decompress::new(true, bits + 16)),
        Wrapper::Auto => None,
    }
}

struct Inflater {
    slot: usize,
    kind: Wrapper,
    bits: u8,
    engine: Option<Decompress>,
    prefix: Option<u8>,
    end: bool,
    adler: u32,
    crc: Crc,
}

struct Progress {
    status: i32,
    consumed: u64,
    produced: u64,
}

impl Inflater {
    fn new(slot: usize, kind: Wrapper, bits: u8) -> Self {
        Self {
            slot,
            kind,
            bits,
            engine: backend(kind, bits),
            prefix: None,
            end: false,
            adler: 1,
            crc: Crc::new(),
        }
    }

    fn checksum(&self) -> u64 {
        u64::from(match self.kind {
            Wrapper::Raw => 0,
            Wrapper::Gzip => self.crc.sum(),
            Wrapper::Zlib | Wrapper::Auto => self.adler,
        })
    }

    fn decode(&mut self, input: &[u8], output: &mut [u8], flush: FlushDecompress) -> Progress {
        if self.end {
            return Progress {
                status: STREAM_END,
                consumed: 0,
                produced: 0,
            };
        }

        if self.engine.is_none() {
            let first = self.prefix.or_else(|| input.first().copied());
            let second = input.get(usize::from(self.prefix.is_none())).copied();
            match (first, second) {
                (Some(a), Some(b)) => {
                    self.kind = if [a, b] == [0x1f, 0x8b] {
                        Wrapper::Gzip
                    } else {
                        Wrapper::Zlib
                    };
                    self.engine = backend(self.kind, self.bits);
                }
                (Some(a), None) if self.prefix.is_none() => {
                    // A split header byte has been consumed by the ABI layer;
                    // retain it for flate2 without charging it on the next call.
                    self.prefix = Some(a);
                    return Progress {
                        status: if flush == FlushDecompress::Finish {
                            BUF_ERROR
                        } else {
                            OK
                        },
                        consumed: 1,
                        produced: 0,
                    };
                }
                _ => {
                    return Progress {
                        status: BUF_ERROR,
                        consumed: 0,
                        produced: 0,
                    }
                }
            }
        }

        let mut joined = Vec::new();
        let carried = if let Some(first) = self.prefix {
            joined.reserve(input.len() + 1);
            joined.push(first);
            joined.extend_from_slice(input);
            1
        } else {
            0
        };
        let input = if carried == 0 { input } else { &joined };
        let engine = self.engine.as_mut().expect("concrete wrapper selected");
        let before_in = engine.total_in();
        let before_out = engine.total_out();
        let status = engine.decompress(input, output, flush);
        let consumed = engine.total_in() - before_in;
        let produced = engine.total_out() - before_out;
        if consumed >= carried {
            self.prefix = None;
        }
        match self.kind {
            Wrapper::Gzip => self.crc.update(&output[..produced as usize]),
            Wrapper::Zlib => self.adler = update_adler(self.adler, &output[..produced as usize]),
            _ => {}
        }

        let status = match status {
            Ok(Status::StreamEnd) => {
                self.end = true;
                STREAM_END
            }
            Ok(Status::Ok) if flush == FlushDecompress::Finish => BUF_ERROR,
            Ok(Status::Ok) => OK,
            Ok(Status::BufError) => BUF_ERROR,
            Err(error) => {
                if let InflateError::NeedDict { dict_id: adler } = error {
                    self.adler = adler;
                    NEED_DICT
                } else {
                    DATA_ERROR
                }
            }
        };
        Progress {
            status,
            consumed: consumed.saturating_sub(carried),
            produced,
        }
    }
}

fn update_adler(adler: u32, bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (adler & 0xffff, adler >> 16);
    for chunk in bytes.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

#[derive(Default)]
struct Abi {
    arena: Option<u64>,
    streams: BTreeMap<u64, Inflater>,
}

impl Abi {
    fn arena(&mut self, mem: &mut GuestMemory) -> Option<u64> {
        if let Some(p) = self.arena {
            return mem.is_mapped(p, ARENA_BYTES).then_some(p);
        }
        let p = mem.allocate_scratch(ARENA_BYTES)?;
        if mem.write_bytes(p, VERSION).is_err()
            || mem.write_bytes(p + MSG_OFFSET, DATA_MESSAGE).is_err()
        {
            mem.release_scratch(p);
            return None;
        }
        self.arena = Some(p);
        Some(p)
    }

    fn init(
        &mut self,
        mem: &mut GuestMemory,
        addr: u64,
        bits: i32,
        version: u64,
        size: u64,
    ) -> i32 {
        if size as u32 != STREAM_BYTES as u32
            || version == 0
            || mem.read_bytes(version, 1).ok().is_none_or(|v| v[0] != b'1')
        {
            return VERSION_ERROR;
        }
        let Some(mut raw) = GuestStream::read(mem, addr) else {
            return STREAM_ERROR;
        };
        if self.streams.contains_key(&addr) {
            return STREAM_ERROR;
        }
        let Some((kind, bits)) = wrapper(bits) else {
            return STREAM_ERROR;
        };
        let used = self
            .streams
            .values()
            .fold(0u64, |set, s| set | (1u64 << s.slot));
        let slot = used.trailing_ones() as usize;
        if slot >= MAX_STREAMS {
            return MEM_ERROR;
        }
        let Some(p) = self.arena(mem) else {
            return MEM_ERROR;
        };
        let codec = Inflater::new(slot, kind, bits);
        raw.set_long(16, 0); // total_in
        raw.set_long(40, 0); // total_out
        raw.set_long(48, 0); // msg
        raw.set_long(56, p + STATE_OFFSET + slot as u64 * 8);
        // zalloc/zfree/opaque are preserved, not executed: flate2 allocates
        // host state and no native pointer is stored in the guest descriptor.
        raw.set_int(88, 2); // data_type: no block/bit metadata exposed by flate2.
        raw.set_long(96, codec.checksum());
        if !raw.write(mem, addr) {
            return STREAM_ERROR;
        }
        self.streams.insert(addr, codec);
        OK
    }

    fn inflate(&mut self, mem: &mut GuestMemory, addr: u64, flush: i32) -> i32 {
        let flush = match flush {
            // Streaming readers consume the final partial output before
            // STREAM_END. Preserve block boundaries, including the header.
            0 => FlushDecompress::NoFlush,
            1..=3 => FlushDecompress::SyncFlush,
            5 => FlushDecompress::Block,
            4 => FlushDecompress::Finish,
            _ => return STREAM_ERROR, // Cannot report Z_TREES boundaries.
        };
        let Some(mut raw) = GuestStream::read(mem, addr) else {
            return STREAM_ERROR;
        };
        let Some(p) = self.arena else {
            return STREAM_ERROR;
        };
        let Some(codec) = self.streams.get_mut(&addr) else {
            return STREAM_ERROR;
        };
        if raw.long(56) != p + STATE_OFFSET + codec.slot as u64 * 8 {
            return STREAM_ERROR;
        }
        let src = raw.long(0);
        let dst = raw.long(24);
        let avail_in = u64::from(raw.int(8));
        let avail_out = u64::from(raw.int(32));
        if (avail_in != 0 && (src == 0 || !mem.is_mapped(src, avail_in)))
            || dst == 0
            || (avail_out != 0 && !mem.is_mapped(dst, avail_out))
        {
            return STREAM_ERROR;
        }
        let in_size = avail_in.min(CHUNK) as usize;
        let out_size = avail_out.min(CHUNK) as usize;
        let Ok(input) = mem.read_bytes(src, in_size) else {
            return STREAM_ERROR;
        };
        let mut output = vec![0; out_size];
        let progress = codec.decode(&input, &mut output, flush);
        if progress.produced != 0
            && mem
                .write_bytes(dst, &output[..progress.produced as usize])
                .is_err()
        {
            return STREAM_ERROR;
        }
        raw.advance(0, 8, 16, progress.consumed);
        raw.advance(24, 32, 40, progress.produced);
        raw.set_long(
            48,
            if progress.status == DATA_ERROR {
                p + MSG_OFFSET
            } else {
                0
            },
        );
        raw.set_long(96, codec.checksum());
        if raw.write(mem, addr) {
            progress.status
        } else {
            STREAM_ERROR
        }
    }

    fn end(&mut self, mem: &mut GuestMemory, addr: u64) -> i32 {
        let Some(mut raw) = GuestStream::read(mem, addr) else {
            return STREAM_ERROR;
        };
        let Some(p) = self.arena else {
            return STREAM_ERROR;
        };
        let Some(codec) = self.streams.get(&addr) else {
            return STREAM_ERROR;
        };
        if raw.long(56) != p + STATE_OFFSET + codec.slot as u64 * 8 {
            return STREAM_ERROR;
        }
        raw.set_long(56, 0);
        if !raw.write(mem, addr) {
            return STREAM_ERROR;
        }
        self.streams.remove(&addr);
        OK
    }
}

fn uncompress(mem: &mut GuestMemory, dst: u64, length: u64, src: u64, src_len: u64) -> i32 {
    if length == 0 {
        return STREAM_ERROR;
    }
    let Ok(cap) = mem.read_u64(length) else {
        return STREAM_ERROR;
    };
    if (src_len != 0 && (src == 0 || !mem.is_mapped(src, src_len)))
        || (cap != 0 && (dst == 0 || !mem.is_mapped(dst, cap)))
    {
        return STREAM_ERROR;
    }
    let mut codec = Inflater::new(0, Wrapper::Zlib, 15);
    let mut in_pos = 0;
    let mut out_pos = 0;
    let mut output = vec![0; cap.clamp(1, CHUNK) as usize];
    let status = loop {
        let in_size = (src_len - in_pos).min(CHUNK);
        let out_size = (cap - out_pos).min(CHUNK);
        let Ok(input) = mem.read_bytes(src + in_pos, in_size as usize) else {
            break STREAM_ERROR;
        };
        // One scratch byte allows a zero-length destination or a full output
        // buffer to distinguish an empty tail from one more byte of data.
        let progress = codec.decode(
            &input,
            &mut output[..out_size.max(1) as usize],
            FlushDecompress::NoFlush,
        );
        in_pos += progress.consumed;
        if progress.produced > out_size {
            break BUF_ERROR;
        }
        if progress.produced != 0 {
            if mem
                .write_bytes(dst + out_pos, &output[..progress.produced as usize])
                .is_err()
            {
                break STREAM_ERROR;
            }
            out_pos += progress.produced;
        }
        match progress.status {
            STREAM_END => break OK,
            DATA_ERROR | NEED_DICT => break DATA_ERROR,
            _ if progress.consumed == 0 && progress.produced == 0 => {
                break if cap == out_pos && src_len != in_pos {
                    BUF_ERROR
                } else {
                    DATA_ERROR
                };
            }
            _ => {}
        }
    };
    if mem.write_u64(length, out_pos).is_ok() {
        status
    } else {
        STREAM_ERROR
    }
}

pub(super) fn install(reg: &mut StubRegistry) {
    let abi = Arc::new(Mutex::new(Abi::default()));
    let version = abi.clone();
    reg.register(
        "zlibVersion",
        stub_handler(move |_, mem, _| {
            StubOutcome::Return(version.lock().unwrap().arena(mem).unwrap_or(0))
        }),
    );
    for (name, sized) in [("inflateInit_", false), ("inflateInit2_", true)] {
        let abi = abi.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, _| {
                let [addr, x, y, z, ..] = a.args;
                let (bits, version, size) = if sized { (x as i32, y, z) } else { (15, x, y) };
                rc(abi.lock().unwrap().init(mem, addr, bits, version, size))
            }),
        );
    }
    let inflate = abi.clone();
    reg.register(
        "inflate",
        stub_handler(move |a, mem, _| {
            rc(inflate
                .lock()
                .unwrap()
                .inflate(mem, a.args[0], a.args[1] as i32))
        }),
    );
    reg.register(
        "inflateEnd",
        stub_handler(move |a, mem, _| rc(abi.lock().unwrap().end(mem, a.args[0]))),
    );
    reg.register(
        "uncompress",
        stub_handler(|a, mem, _| rc(uncompress(mem, a.args[0], a.args[1], a.args[2], a.args[3]))),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    const STREAM: u64 = 0x1000;
    const SOURCE: u64 = 0x1200;
    const DEST: u64 = 0x1600;
    const DATA: &[u8] = b"hello world\nhello world\nhello world\n";
    const ZLIB: &[u8] = &[
        120, 156, 203, 72, 205, 201, 201, 87, 40, 207, 47, 202, 73, 225, 202, 192, 193, 6, 0, 249,
        174, 13, 51,
    ];
    const RAW: &[u8] = &[
        203, 72, 205, 201, 201, 87, 40, 207, 47, 202, 73, 225, 202, 192, 193, 6, 0,
    ];
    const GZIP: &[u8] = &[
        31, 139, 8, 0, 0, 0, 0, 0, 0, 10, 203, 72, 205, 201, 201, 87, 40, 207, 47, 202, 73, 225,
        202, 192, 193, 6, 0, 140, 248, 9, 235, 36, 0, 0, 0,
    ];

    fn setup() -> (StubRegistry, GuestMemory, u64) {
        let mut r = StubRegistry::new();
        install(&mut r);
        let mut m = GuestMemory::new();
        m.map_region(STREAM, 0x1000);
        let StubOutcome::Return(version) =
            r.dispatch("_zlibVersion", [0; 8], 0, 0, 0, &mut m).unwrap()
        else {
            panic!("no version")
        };
        assert_eq!(
            m.read_cstring(version, 64).unwrap(),
            "1-wineglass (flate2 1.1.11, zlib-rs)"
        );
        assert_eq!(
            r.dispatch("_zlibVersion", [0; 8], 0, 0, 0, &mut m),
            Some(StubOutcome::Return(version))
        );
        (r, m, version)
    }

    fn call(r: &mut StubRegistry, m: &mut GuestMemory, name: &str, a: [u64; 4]) -> StubOutcome {
        r.dispatch(name, [a[0], a[1], a[2], a[3], 0, 0, 0, 0], 0, 0, 0, m)
            .unwrap()
    }

    fn buffers(m: &mut GuestMemory, src: u64, n: u32, dst: u64, cap: u32) {
        m.write_u64(STREAM, src).unwrap();
        m.write_u32(STREAM + 8, n).unwrap();
        m.write_u64(STREAM + 24, dst).unwrap();
        m.write_u32(STREAM + 32, cap).unwrap();
    }

    #[test]
    fn block_flush_streaming_returns_decoded_bytes() {
        let (mut r, mut m, v) = setup();
        m.write_bytes(SOURCE, ZLIB).unwrap();
        buffers(&mut m, SOURCE, ZLIB.len() as u32, DEST, 64);
        assert_eq!(
            call(&mut r, &mut m, "_inflateInit2_", [STREAM, 47, v, 112]),
            rc(OK)
        );
        let mut statuses = Vec::new();
        for _ in 0..8 {
            let code = call(&mut r, &mut m, "_inflate", [STREAM, 5, 0, 0]);
            statuses.push(code.clone());
            if code == rc(STREAM_END) {
                break;
            }
        }
        assert_eq!(statuses, [rc(OK), rc(OK), rc(STREAM_END)]);
        assert_eq!(m.read_bytes(DEST, DATA.len()).unwrap(), DATA);
        assert_eq!(
            call(&mut r, &mut m, "_inflateEnd", [STREAM, 0, 0, 0]),
            rc(OK)
        );
    }

    #[test]
    fn guest_inflate_init_default_layout_and_status() {
        let (mut r, mut m, v) = setup();
        m.write_bytes(SOURCE, ZLIB).unwrap();
        buffers(&mut m, SOURCE, ZLIB.len() as u32, DEST, 64);
        m.write_u64(STREAM + 80, 0xdead_beef).unwrap(); // opaque preserved.
        assert_eq!(
            call(&mut r, &mut m, "_inflateInit_", [STREAM, v, 112, 0]),
            rc(OK)
        );
        assert_eq!(
            call(&mut r, &mut m, "_inflate", [STREAM, 0, 0, 0]),
            rc(STREAM_END)
        );
        assert_eq!(m.read_bytes(DEST, DATA.len()).unwrap(), DATA);
        assert_eq!(m.read_u64(STREAM + 16).unwrap(), ZLIB.len() as u64);
        assert_eq!(m.read_u64(STREAM + 40).unwrap(), DATA.len() as u64);
        assert_eq!(m.read_u64(STREAM + 96).unwrap(), 0xf9ae_0d33);
        assert_eq!(m.read_u64(STREAM + 80).unwrap(), 0xdead_beef);
        assert_eq!(
            call(&mut r, &mut m, "_inflateEnd", [STREAM, 0, 0, 0]),
            rc(OK)
        );
        assert_eq!(m.read_u64(STREAM + 56).unwrap(), 0);
        assert_eq!(
            call(&mut r, &mut m, "_inflateEnd", [STREAM, 0, 0, 0]),
            rc(STREAM_ERROR)
        );
    }

    #[test]
    fn guest_inflate_auto_accepts_gzip_or_zlib_with_a_split_header() {
        for encoded in [GZIP, ZLIB] {
            let (mut r, mut m, v) = setup();
            m.write_bytes(SOURCE, encoded).unwrap();
            buffers(&mut m, SOURCE, 1, DEST, 64);
            assert_eq!(
                call(&mut r, &mut m, "_inflateInit2_", [STREAM, 47, v, 112]),
                rc(OK)
            );
            assert_eq!(call(&mut r, &mut m, "_inflate", [STREAM, 0, 0, 0]), rc(OK));
            assert_eq!(m.read_u64(STREAM + 16).unwrap(), 1);
            assert_eq!(m.read_u64(STREAM).unwrap(), SOURCE + 1);
            assert_eq!(m.read_u32(STREAM + 8).unwrap(), 0);
            m.write_u32(STREAM + 8, (encoded.len() - 1) as u32).unwrap();
            assert_eq!(
                call(&mut r, &mut m, "_inflate", [STREAM, 2, 0, 0]),
                rc(STREAM_END)
            );
            assert_eq!(m.read_u64(STREAM + 16).unwrap(), encoded.len() as u64);
            assert_eq!(m.read_bytes(DEST, DATA.len()).unwrap(), DATA);
            assert_eq!(
                call(&mut r, &mut m, "_inflateEnd", [STREAM, 0, 0, 0]),
                rc(OK)
            );
        }
    }

    #[test]
    fn guest_inflate_validates_version_destination_and_opaque_state() {
        let (mut r, mut m, v) = setup();
        m.write_bytes(SOURCE, RAW).unwrap();
        buffers(&mut m, SOURCE, RAW.len() as u32, 0xffff_ffff, 64);
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_inflateInit2_",
                [STREAM, (-15i32) as u32 as u64, v, 111]
            ),
            rc(VERSION_ERROR)
        );
        assert_eq!(m.read_u64(STREAM + 56).unwrap(), 0);
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_inflateInit2_",
                [STREAM, (-15i32) as u32 as u64, v, 112]
            ),
            rc(OK)
        );
        assert_eq!(
            call(&mut r, &mut m, "_inflate", [STREAM, 2, 0, 0]),
            rc(STREAM_ERROR)
        );
        assert_eq!(m.read_u64(STREAM + 16).unwrap(), 0);
        m.write_u64(STREAM + 24, DEST).unwrap();
        assert_eq!(
            call(&mut r, &mut m, "_inflate", [STREAM, 2, 0, 0]),
            rc(STREAM_END)
        );
        assert_eq!(m.read_bytes(DEST, DATA.len()).unwrap(), DATA);
        assert_eq!(m.read_u64(STREAM + 96).unwrap(), 0);
        m.write_u64(STREAM + 56, 1).unwrap();
        assert_eq!(
            call(&mut r, &mut m, "_inflateEnd", [STREAM, 0, 0, 0]),
            rc(STREAM_ERROR)
        );
    }

    #[test]
    fn guest_uncompress_reports_output_length_and_real_codec_failures() {
        let (mut r, mut m, _) = setup();
        m.write_bytes(SOURCE, ZLIB).unwrap();
        let size = STREAM;
        m.write_u64(size, 64).unwrap();
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_uncompress",
                [DEST, size, SOURCE, ZLIB.len() as u64]
            ),
            rc(OK)
        );
        assert_eq!(m.read_u64(size).unwrap(), DATA.len() as u64);
        assert_eq!(m.read_bytes(DEST, DATA.len()).unwrap(), DATA);
        m.write_u64(size, 3).unwrap();
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_uncompress",
                [DEST, size, SOURCE, ZLIB.len() as u64]
            ),
            rc(BUF_ERROR)
        );
        assert_eq!(m.read_u64(size).unwrap(), 3);
        m.write_u64(size, 64).unwrap();
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_uncompress",
                [DEST, size, SOURCE, (ZLIB.len() - 1) as u64]
            ),
            rc(DATA_ERROR)
        );
        assert_eq!(m.read_u64(size).unwrap(), DATA.len() as u64);
    }
}
