//! Streaming zlib deflate for Darwin LP64 without host pointers in guest memory.

use super::{stub_handler, GuestMemory, StubOutcome, StubRegistry};
use flate2::{Compress, Compression, Crc, FlushCompress, Status};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const SIZE: u64 = 112;
const NEXT_IN: u64 = 0;
const AVAIL_IN: u64 = 8;
const TOTAL_IN: u64 = 16;
const NEXT_OUT: u64 = 24;
const AVAIL_OUT: u64 = 32;
const TOTAL_OUT: u64 = 40;
const MSG: u64 = 48;
const STATE: u64 = 56;
const ZALLOC: u64 = 64;
const ZFREE: u64 = 72;
const DATA_TYPE: u64 = 88;
const ADLER: u64 = 96;

const Z_OK: i32 = 0;
const Z_STREAM_END: i32 = 1;
const Z_STREAM_ERROR: i32 = -2;
const Z_DATA_ERROR: i32 = -3;
const Z_MEM_ERROR: i32 = -4;
const Z_BUF_ERROR: i32 = -5;
const Z_VERSION_ERROR: i32 = -6;
const MAX_STREAMS: usize = 32;
const MAX_BUFFER: u32 = 16 * 1024 * 1024;

enum Checksum {
    Raw,
    Adler { a: u32, b: u32 },
    Gzip(Crc),
}

impl Checksum {
    fn update(&mut self, data: &[u8]) {
        match self {
            Self::Raw => {}
            Self::Adler { a, b } => {
                // Modulo every 5552 bytes keeps both u32 sums in range.
                for chunk in data.chunks(5552) {
                    for &d in chunk {
                        *a += u32::from(d);
                        *b += *a;
                    }
                    *a %= 65521;
                    *b %= 65521;
                }
            }
            Self::Gzip(crc) => crc.update(data),
        }
    }

    fn value(&self) -> u64 {
        u64::from(match self {
            Self::Raw => 1,
            Self::Adler { a, b } => (*b << 16) | *a,
            Self::Gzip(crc) => crc.sum(),
        })
    }
}

struct Deflater {
    token: u64,
    compressor: Compress,
    checksum: Checksum,
    started: bool,
    ended: bool,
}

type Streams = HashMap<u64, Deflater>;
type Operation = fn(&mut Streams, &mut GuestMemory, [u64; 8]) -> i32;

pub(super) fn install(reg: &mut StubRegistry) {
    let streams = Arc::new(Mutex::new(Streams::new()));
    let ops: [(&str, Operation); 3] = [
        ("deflateInit2_", init),
        ("deflate", compress),
        ("deflateEnd", end),
    ];
    for (name, op) in ops {
        let streams = Arc::clone(&streams);
        reg.register(
            name,
            stub_handler(move |args, mem, _| {
                let rc = streams.lock().map_or(Z_STREAM_ERROR, |mut streams| {
                    op(&mut streams, mem, args.args)
                });
                StubOutcome::Return(u64::from(rc as u32))
            }),
        );
    }
}

fn init(streams: &mut Streams, mem: &mut GuestMemory, args: [u64; 8]) -> i32 {
    let [addr, level, method, window, mem_level, strategy, version, stream_size] = args;
    // The zlib ABI checks the version's first byte and the layout size.
    if stream_size as u32 != SIZE as u32
        || version == 0
        || mem.read_bytes(version, 1).ok().as_deref() != Some(b"1")
    {
        return Z_VERSION_ERROR;
    }
    if addr == 0 || !mem.is_mapped(addr, SIZE) || streams.contains_key(&addr) {
        return Z_STREAM_ERROR;
    }
    // flate2 uses its backend's default memory level and strategy. It cannot
    // invoke guest allocator callbacks; don't pretend these settings worked.
    if method as i32 != 8
        || mem_level as i32 != 8
        || strategy as i32 != 0
        || mem.read_u64(addr + ZALLOC).ok() != Some(0)
        || mem.read_u64(addr + ZFREE).ok() != Some(0)
    {
        return Z_STREAM_ERROR;
    }
    let level = match level as i32 {
        -1 => Compression::default(),
        n @ 0..=9 => Compression::new(n as u32),
        _ => return Z_STREAM_ERROR,
    };
    if streams.len() >= MAX_STREAMS {
        return Z_MEM_ERROR;
    }
    let (compressor, checksum) = match window as i32 {
        n @ 8..=15 => (
            Compress::new_with_window_bits(level, true, n.max(9) as u8),
            Checksum::Adler { a: 1, b: 0 },
        ),
        n @ -15..=-9 => (
            Compress::new_with_window_bits(level, false, (-n) as u8),
            Checksum::Raw,
        ),
        n @ 25..=31 => (
            Compress::new_gzip(level, (n - 16) as u8),
            Checksum::Gzip(Crc::new()),
        ),
        _ => return Z_STREAM_ERROR,
    };
    let Some(token) = mem.allocate_scratch(1) else {
        return Z_MEM_ERROR;
    };
    // These fields are all inside the z_stream mapping checked above.
    mem.write_u64(addr + TOTAL_IN, 0).unwrap();
    mem.write_u64(addr + TOTAL_OUT, 0).unwrap();
    mem.write_u64(addr + MSG, 0).unwrap();
    mem.write_u64(addr + STATE, token).unwrap();
    // The backend doesn't expose the optional binary/text guess.
    mem.write_u32(addr + DATA_TYPE, 2).unwrap();
    mem.write_u64(addr + ADLER, checksum.value()).unwrap();
    streams.insert(
        addr,
        Deflater {
            token,
            compressor,
            started: matches!(checksum, Checksum::Raw),
            checksum,
            ended: false,
        },
    );
    Z_OK
}

fn stream_at<'a>(
    streams: &'a mut Streams,
    mem: &GuestMemory,
    addr: u64,
) -> Option<&'a mut Deflater> {
    if addr == 0 || !mem.is_mapped(addr, SIZE) {
        return None;
    }
    let s = streams.get_mut(&addr)?;
    (mem.read_u64(addr + STATE).ok()? == s.token).then_some(s)
}

fn overlaps_stream(addr: u64, buf: u64, len: u32) -> bool {
    len != 0 && buf < addr + SIZE && buf.saturating_add(u64::from(len)) > addr
}

fn compress(streams: &mut Streams, mem: &mut GuestMemory, args: [u64; 8]) -> i32 {
    let addr = args[0];
    let Some(s) = stream_at(streams, mem, addr) else {
        return Z_STREAM_ERROR;
    };
    let flush = match args[1] as i32 {
        0 => FlushCompress::None,
        1 => FlushCompress::Partial,
        2 => FlushCompress::Sync,
        3 => FlushCompress::Full,
        4 => FlushCompress::Finish,
        _ => return Z_STREAM_ERROR,
    };
    let next_in = mem.read_u64(addr + NEXT_IN).unwrap();
    let next_out = mem.read_u64(addr + NEXT_OUT).unwrap();
    let avail_in = mem.read_u32(addr + AVAIL_IN).unwrap();
    let avail_out = mem.read_u32(addr + AVAIL_OUT).unwrap();
    if next_out == 0
        || (next_in == 0 && avail_in != 0)
        || (s.ended && flush != FlushCompress::Finish)
    {
        return Z_STREAM_ERROR;
    }
    if avail_out == 0 || avail_in > MAX_BUFFER || avail_out > MAX_BUFFER {
        return Z_BUF_ERROR;
    }
    if (avail_in != 0 && !mem.is_mapped(next_in, u64::from(avail_in)))
        || !mem.is_mapped(next_out, u64::from(avail_out))
        || overlaps_stream(addr, next_out, avail_out)
    {
        return Z_STREAM_ERROR;
    }
    if s.ended {
        return if avail_in == 0 {
            Z_STREAM_END
        } else {
            Z_BUF_ERROR
        };
    }
    let Ok(input) = mem.read_bytes(next_in, avail_in as usize) else {
        return Z_STREAM_ERROR;
    };
    let mut output = vec![0; avail_out as usize];
    let before_in = s.compressor.total_in();
    let before_out = s.compressor.total_out();
    let status = s.compressor.compress(&input, &mut output, flush);
    let total_in = s.compressor.total_in();
    let total_out = s.compressor.total_out();
    let consumed = (total_in - before_in) as u32;
    let produced = (total_out - before_out) as u32;
    s.started |= consumed != 0 || produced != 0;
    s.checksum.update(&input[..consumed as usize]);
    mem.write_bytes(next_out, &output[..produced as usize])
        .unwrap();
    mem.write_u64(addr + NEXT_IN, next_in + u64::from(consumed))
        .unwrap();
    mem.write_u32(addr + AVAIL_IN, avail_in - consumed).unwrap();
    mem.write_u64(addr + TOTAL_IN, total_in).unwrap();
    mem.write_u64(addr + NEXT_OUT, next_out + u64::from(produced))
        .unwrap();
    mem.write_u32(addr + AVAIL_OUT, avail_out - produced)
        .unwrap();
    mem.write_u64(addr + TOTAL_OUT, total_out).unwrap();
    mem.write_u64(addr + ADLER, s.checksum.value()).unwrap();

    match status {
        Ok(Status::Ok) => Z_OK,
        Ok(Status::BufError) => Z_BUF_ERROR,
        Ok(Status::StreamEnd) => {
            s.ended = true;
            Z_STREAM_END
        }
        Err(_) => Z_STREAM_ERROR,
    }
}

fn end(streams: &mut Streams, mem: &mut GuestMemory, args: [u64; 8]) -> i32 {
    let addr = args[0];
    let Some(s) = stream_at(streams, mem, addr) else {
        return Z_STREAM_ERROR;
    };
    let rc = if s.started && !s.ended {
        Z_DATA_ERROR
    } else {
        Z_OK
    };
    let token = s.token;
    streams.remove(&addr);
    mem.write_u64(addr + STATE, 0).unwrap();
    mem.release_scratch(token);
    rc
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    const STRM: u64 = 0x1_0000_1000;
    const VERSION: u64 = STRM + 0x100;
    const IN: u64 = STRM + 0x200;
    const OUT: u64 = STRM + 0x800;

    fn fixture() -> (StubRegistry, GuestMemory) {
        let mut reg = StubRegistry::new();
        install(&mut reg);
        let mut mem = GuestMemory::new();
        mem.map_region(STRM, 0x1000);
        mem.write_bytes(VERSION, b"1.2.13\0").unwrap();
        (reg, mem)
    }

    fn call(reg: &mut StubRegistry, mem: &mut GuestMemory, name: &str, args: [u64; 8]) -> i32 {
        match reg.dispatch(name, args, 0, 0, 0, mem) {
            Some(StubOutcome::Return(code)) => {
                assert!(code <= u32::MAX as u64);
                code as i32
            }
            got => panic!("missing zlib status: {got:?}"),
        }
    }

    fn init_args(window: i32) -> [u64; 8] {
        [STRM, (-1i32) as u64, 8, window as u64, 8, 0, VERSION, SIZE]
    }

    fn op_args(flush: u64) -> [u64; 8] {
        [STRM, flush, 0, 0, 0, 0, 0, 0]
    }

    fn setup_io(mem: &mut GuestMemory, data: &[u8], capacity: u32) {
        mem.write_bytes(IN, data).unwrap();
        mem.write_u64(STRM + NEXT_IN, IN).unwrap();
        mem.write_u32(STRM + AVAIL_IN, data.len() as u32).unwrap();
        mem.write_u64(STRM + NEXT_OUT, OUT).unwrap();
        mem.write_u32(STRM + AVAIL_OUT, capacity).unwrap();
    }

    #[test]
    fn guest_deflate_fragmented_finish_round_trips_zlib_raw_and_gzip() {
        let (mut reg, mut mem) = fixture();
        let data = b"Wineglass guest compression is streaming.\0".repeat(12);
        for window in [8, 15, -15, 31] {
            assert_eq!(
                call(&mut reg, &mut mem, "_deflateInit2_", init_args(window)),
                Z_OK
            );
            let token = mem.read_u64(STRM + STATE).unwrap();
            assert!(mem.is_mapped(token, 1));
            assert_eq!(mem.read_u64(STRM + TOTAL_IN).unwrap(), 0);
            assert_eq!(mem.read_u64(STRM + TOTAL_OUT).unwrap(), 0);
            assert_eq!(
                mem.read_u64(STRM + ADLER).unwrap(),
                if window == 31 { 0 } else { 1 }
            );

            setup_io(&mut mem, &data, 7);
            let mut compressed = vec![];
            let mut finished = false;
            for _ in 0..64 {
                mem.write_bytes(OUT, &[0xa5; 8]).unwrap();
                mem.write_u64(STRM + NEXT_OUT, OUT).unwrap();
                mem.write_u32(STRM + AVAIL_OUT, 7).unwrap();
                let rc = call(&mut reg, &mut mem, "_deflate", op_args(4));
                assert!(rc == Z_OK || rc == Z_STREAM_END, "rc={rc}, window={window}");
                let n = 7 - mem.read_u32(STRM + AVAIL_OUT).unwrap();
                compressed.extend(mem.read_bytes(OUT, n as usize).unwrap());
                assert_eq!(mem.read_u64(STRM + NEXT_OUT).unwrap(), OUT + u64::from(n));
                assert_eq!(
                    mem.read_u64(STRM + TOTAL_OUT).unwrap(),
                    compressed.len() as u64
                );
                let consumed =
                    data.len() as u64 - u64::from(mem.read_u32(STRM + AVAIL_IN).unwrap());
                assert_eq!(mem.read_u64(STRM + NEXT_IN).unwrap(), IN + consumed);
                assert_eq!(mem.read_u64(STRM + TOTAL_IN).unwrap(), consumed);
                assert_eq!(mem.read_bytes(OUT + 7, 1).unwrap(), [0xa5]);
                if rc == Z_STREAM_END {
                    finished = true;
                    break;
                }
            }
            assert!(finished && compressed.len() > 7);
            assert_eq!(mem.read_u32(STRM + AVAIL_IN).unwrap(), 0);
            let mut decoded = vec![];
            let n = compressed.len();
            match window {
                31 => {
                    flate2::read::GzDecoder::new(&compressed[..])
                        .read_to_end(&mut decoded)
                        .unwrap();
                    let crc = u32::from_le_bytes(compressed[n - 8..n - 4].try_into().unwrap());
                    assert_eq!(mem.read_u64(STRM + ADLER).unwrap(), u64::from(crc));
                }
                -15 => {
                    flate2::read::DeflateDecoder::new(&compressed[..])
                        .read_to_end(&mut decoded)
                        .unwrap();
                    assert_eq!(mem.read_u64(STRM + ADLER).unwrap(), 1);
                }
                _ => {
                    flate2::read::ZlibDecoder::new(&compressed[..])
                        .read_to_end(&mut decoded)
                        .unwrap();
                    let adler = u32::from_be_bytes(compressed[n - 4..n].try_into().unwrap());
                    assert_eq!(mem.read_u64(STRM + ADLER).unwrap(), u64::from(adler));
                }
            }
            assert_eq!(decoded, data);
            assert_eq!(call(&mut reg, &mut mem, "_deflateEnd", op_args(0)), Z_OK);
            assert_eq!(mem.read_u64(STRM + STATE).unwrap(), 0);
            assert!(!mem.is_mapped(token, 1));
            assert_eq!(
                call(&mut reg, &mut mem, "_deflateEnd", op_args(0)),
                Z_STREAM_ERROR
            );
        }
    }

    #[test]
    fn guest_deflate_accepts_sync_flush_then_additional_input() {
        let (mut reg, mut mem) = fixture();
        assert_eq!(
            call(&mut reg, &mut mem, "deflateInit2_", init_args(15)),
            Z_OK
        );
        setup_io(&mut mem, b"first ", 128);
        assert_eq!(call(&mut reg, &mut mem, "deflate", op_args(2)), Z_OK);
        assert_eq!(mem.read_u64(STRM + TOTAL_IN).unwrap(), 6);
        let count = mem.read_u64(STRM + TOTAL_OUT).unwrap() as usize;
        let mut compressed = mem.read_bytes(OUT, count).unwrap();
        setup_io(&mut mem, b"second", 128);
        assert_eq!(
            call(&mut reg, &mut mem, "deflate", op_args(4)),
            Z_STREAM_END
        );
        let total = mem.read_u64(STRM + TOTAL_OUT).unwrap() as usize;
        compressed.extend(mem.read_bytes(OUT, total - count).unwrap());
        let mut decoded = vec![];
        flate2::read::ZlibDecoder::new(&compressed[..])
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, b"first second");
        assert_eq!(call(&mut reg, &mut mem, "deflateEnd", op_args(0)), Z_OK);
    }

    #[test]
    fn guest_deflate_rejects_bad_abi_unsupported_options_and_unmapped_buffers() {
        let (mut reg, mut mem) = fixture();
        let standard = init_args(15);
        for (i, setting, code) in [
            (7, 56, Z_VERSION_ERROR),
            (6, 0, Z_VERSION_ERROR),
            (2, 7, Z_STREAM_ERROR),
            (3, 32, Z_STREAM_ERROR),
            (4, 7, Z_STREAM_ERROR),
            (5, 1, Z_STREAM_ERROR),
        ] {
            let mut args = standard;
            args[i] = setting;
            assert_eq!(call(&mut reg, &mut mem, "deflateInit2_", args), code);
            assert_eq!(mem.read_u64(STRM + STATE).unwrap(), 0);
        }
        mem.write_u64(STRM + ZALLOC, 1).unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, "deflateInit2_", standard),
            Z_STREAM_ERROR
        );
        mem.write_u64(STRM + ZALLOC, 0).unwrap();
        assert_eq!(call(&mut reg, &mut mem, "deflateInit2_", standard), Z_OK);

        setup_io(&mut mem, b"input", 0);
        assert_eq!(call(&mut reg, &mut mem, "deflate", op_args(0)), Z_BUF_ERROR);
        mem.write_u32(STRM + AVAIL_OUT, MAX_BUFFER + 1).unwrap();
        assert_eq!(call(&mut reg, &mut mem, "deflate", op_args(0)), Z_BUF_ERROR);
        mem.write_u32(STRM + AVAIL_OUT, 7).unwrap();
        mem.write_u64(STRM + NEXT_OUT, STRM + 0xffc).unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, "deflate", op_args(0)),
            Z_STREAM_ERROR
        );
        assert_eq!(mem.read_u64(STRM + TOTAL_IN).unwrap(), 0);
        setup_io(&mut mem, b"input", 128);
        assert_eq!(
            call(&mut reg, &mut mem, "deflate", op_args(5)),
            Z_STREAM_ERROR
        );
        assert_eq!(call(&mut reg, &mut mem, "deflate", op_args(0)), Z_OK);
        assert_eq!(
            call(&mut reg, &mut mem, "deflateEnd", op_args(0)),
            Z_DATA_ERROR
        );
        assert_eq!(mem.read_u64(STRM + STATE).unwrap(), 0);
    }
}
