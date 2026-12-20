//! Content-Encoding decoding for mediated host HTTP responses.
//!
//! [`super::parse_http_response`] returns the body exactly as it arrived on the
//! wire. When a guest asks for `Accept-Encoding: gzip` (libcurl, NSURLSession
//! and friends all do by default) the server answers with a deflate stream and
//! a `Content-Encoding: gzip` header, so every consumer of the host transport
//! has to undo the coding before it can read the payload. The Foundation HTTP
//! layer does that for its own callers, but the transport itself did not, which
//! left non-Foundation callers (and any future one) holding compressed bytes.
//!
//! This module decodes RFC 1952 (gzip), RFC 1950 (zlib) and RFC 1951 (raw
//! deflate) in safe Rust with no extra dependencies: the host crate does not
//! take a compression dependency and does not rely on a platform zlib, so the
//! same code runs on Linux, Android and Windows. Decoding is bounded by
//! [`MAX_DECODED_BODY`] so a hostile response cannot inflate without limit.
//!
//! Integration is one call after the response is parsed:
//!
//! ```ignore
//! let mut response = parse_http_response(&raw)?;
//! match gzip_decode::decode_response(&mut response.headers, &mut response.body) {
//!     Ok(true) => {}                                  // body replaced with identity bytes
//!     Ok(false) => {}                                 // nothing to do
//!     Err(error) => eprintln!("[wineglass:net] content-encoding.decode-failed error={error}"),
//! }
//! ```
//!
//! On success the coding header is removed, `Content-Length` is rewritten to the
//! decoded size, and a single log line records the before/after byte counts. On
//! failure the response is left untouched so the caller still sees what the
//! server sent; the Foundation layer keeps its own stricter `-1015` mapping.

use std::collections::HashMap;
use std::fmt;
use std::sync::OnceLock;

/// Hard cap on a decoded response body (64 MiB), matching the Foundation HTTP
/// layer's own decoded-body bound.
pub const MAX_DECODED_BODY: usize = 64 * 1024 * 1024;

/// Why a `Content-Encoding` body could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// A coding this module does not implement (for example `br` or `zstd`).
    Unsupported(String),
    /// The stream is structurally invalid.
    Corrupt(&'static str),
    /// The stream ended in the middle of a header, block or trailer.
    Truncated,
    /// The decoded body would exceed the configured bound.
    TooLarge,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(encoding) => write!(f, "unsupported content-encoding {encoding:?}"),
            Self::Corrupt(why) => write!(f, "corrupt encoded body: {why}"),
            Self::Truncated => write!(f, "truncated encoded body"),
            Self::TooLarge => write!(f, "decoded body exceeds limit"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Decodes a response body according to its `Content-Encoding` header.
///
/// The header lookup is case-insensitive. Returns `Ok(true)` when the body was
/// replaced with the decoded bytes, `Ok(false)` when there was nothing to do,
/// and `Err` when the coding is unknown or the stream is invalid. The response
/// is not modified on error.
pub fn decode_response(
    headers: &mut HashMap<String, String>,
    body: &mut Vec<u8>,
) -> Result<bool, DecodeError> {
    decode_response_with_limit(headers, body, MAX_DECODED_BODY)
}

/// [`decode_response`] with an explicit decoded-size bound.
pub fn decode_response_with_limit(
    headers: &mut HashMap<String, String>,
    body: &mut Vec<u8>,
    limit: usize,
) -> Result<bool, DecodeError> {
    let Some(key) = headers
        .keys()
        .find(|k| k.eq_ignore_ascii_case("content-encoding"))
        .cloned()
    else {
        return Ok(false);
    };
    let encoding = headers[&key].trim().to_ascii_lowercase();
    let raw: &[u8] = body;
    let decoded = match encoding.as_str() {
        "gzip" | "x-gzip" => decode_gzip(raw, limit),
        // RFC 2616 says "deflate" is the zlib wrapper, but a fair number of
        // servers send a bare deflate stream instead. The first two bytes of a
        // raw stream can look like a zlib header with a nonsense method, so any
        // zlib failure (not just a corrupt checksum) has to fall back to raw
        // inflate. A size-limit failure is real and must not be retried.
        "deflate" => match decode_zlib(raw, limit) {
            Err(DecodeError::TooLarge) => Err(DecodeError::TooLarge),
            Ok(out) => Ok(out),
            Err(zlib_error) => decode_deflate(raw, limit).map_err(|raw_error| match raw_error {
                DecodeError::TooLarge => DecodeError::TooLarge,
                _ => zlib_error,
            }),
        },
        other => return Err(DecodeError::Unsupported(other.to_string())),
    }?;

    let compressed_len = body.len();
    *body = decoded;
    headers.remove(&key);
    if let Some(len_key) = headers
        .keys()
        .find(|k| k.eq_ignore_ascii_case("content-length"))
        .cloned()
    {
        headers.insert(len_key, body.len().to_string());
    }
    eprintln!(
        "[wineglass:net] content-encoding.decode encoding={encoding} compressed={compressed_len} decoded={}",
        body.len()
    );
    Ok(true)
}

/// Decodes one or more concatenated gzip members (RFC 1952).
pub fn decode_gzip(data: &[u8], limit: usize) -> Result<Vec<u8>, DecodeError> {
    let mut out = Vec::new();
    let mut rest = data;
    loop {
        let (member, consumed) = gzip_member(rest, limit.saturating_sub(out.len()))?;
        out.extend_from_slice(&member);
        rest = &rest[consumed..];
        if rest.is_empty() {
            return Ok(out);
        }
        // RFC 1952 lets a stream be padded with trailing zero bytes.
        if rest.iter().all(|&byte| byte == 0) {
            return Ok(out);
        }
        if rest.len() < 2 || rest[0] != 0x1f || rest[1] != 0x8b {
            return Err(DecodeError::Corrupt("trailing bytes after gzip member"));
        }
    }
}

fn gzip_member(data: &[u8], limit: usize) -> Result<(Vec<u8>, usize), DecodeError> {
    if data.len() < 10 {
        return Err(DecodeError::Truncated);
    }
    if data[0] != 0x1f || data[1] != 0x8b {
        return Err(DecodeError::Corrupt("gzip magic"));
    }
    if data[2] != 8 {
        return Err(DecodeError::Unsupported(format!(
            "gzip compression method {}",
            data[2]
        )));
    }
    let flags = data[3];
    if flags & 0xe0 != 0 {
        return Err(DecodeError::Corrupt("gzip reserved flag bits set"));
    }
    let mut pos = 10; // ID1 ID2 CM FLG MTIME(4) XFL OS
    if flags & 0x04 != 0 {
        if data.len() < pos + 2 {
            return Err(DecodeError::Truncated);
        }
        let xlen = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2 + xlen;
        if data.len() < pos {
            return Err(DecodeError::Truncated);
        }
    }
    for name_flag in [0x08u8, 0x10] {
        if flags & name_flag != 0 {
            let Some(end) = data[pos..].iter().position(|&byte| byte == 0) else {
                return Err(DecodeError::Truncated);
            };
            pos += end + 1;
        }
    }
    if flags & 0x02 != 0 {
        pos += 2; // header CRC16, not verified
        if data.len() < pos {
            return Err(DecodeError::Truncated);
        }
    }

    let (out, consumed) = inflate(&data[pos..], limit)?;
    let trailer = pos + consumed;
    if data.len() < trailer + 8 {
        return Err(DecodeError::Truncated);
    }
    let want_crc = u32::from_le_bytes([
        data[trailer],
        data[trailer + 1],
        data[trailer + 2],
        data[trailer + 3],
    ]);
    let want_size = u32::from_le_bytes([
        data[trailer + 4],
        data[trailer + 5],
        data[trailer + 6],
        data[trailer + 7],
    ]);
    if crc32(&out) != want_crc {
        return Err(DecodeError::Corrupt("gzip crc32 mismatch"));
    }
    if out.len() as u32 != want_size {
        return Err(DecodeError::Corrupt("gzip length mismatch"));
    }
    Ok((out, trailer + 8))
}

/// Decodes a zlib-wrapped deflate stream (RFC 1950).
pub fn decode_zlib(data: &[u8], limit: usize) -> Result<Vec<u8>, DecodeError> {
    if data.len() < 2 {
        return Err(DecodeError::Truncated);
    }
    let (cmf, flg) = (data[0], data[1]);
    if cmf & 0x0f != 8 {
        return Err(DecodeError::Unsupported(format!(
            "zlib compression method {}",
            cmf & 0x0f
        )));
    }
    if cmf >> 4 > 7 {
        return Err(DecodeError::Corrupt("zlib window size"));
    }
    if ((cmf as u16) << 8 | flg as u16) % 31 != 0 {
        return Err(DecodeError::Corrupt("zlib header check"));
    }
    if flg & 0x20 != 0 {
        return Err(DecodeError::Unsupported("zlib preset dictionary".into()));
    }
    let (out, consumed) = inflate(&data[2..], limit)?;
    let trailer = 2 + consumed;
    if data.len() < trailer + 4 {
        return Err(DecodeError::Truncated);
    }
    let want = u32::from_be_bytes([
        data[trailer],
        data[trailer + 1],
        data[trailer + 2],
        data[trailer + 3],
    ]);
    if adler32(&out) != want {
        return Err(DecodeError::Corrupt("zlib adler32 mismatch"));
    }
    Ok(out)
}

/// Decodes a bare deflate stream with no wrapper (the fallback some servers use
/// for `Content-Encoding: deflate`).
pub fn decode_deflate(data: &[u8], limit: usize) -> Result<Vec<u8>, DecodeError> {
    inflate(data, limit).map(|(out, _)| out)
}

/// Inflates one deflate stream, returning the output and the number of input
/// bytes the stream occupied (rounded up to the next byte boundary).
fn inflate(data: &[u8], limit: usize) -> Result<(Vec<u8>, usize), DecodeError> {
    let mut reader = BitReader::new(data);
    let mut out = Vec::new();
    loop {
        let last = reader.bits(1)?;
        match reader.bits(2)? {
            0 => stored_block(&mut reader, &mut out, limit)?,
            1 => {
                let (literals, distances) = fixed_tables();
                compressed_block(&mut reader, &mut out, limit, literals, distances)?;
            }
            2 => {
                let (literals, distances) = dynamic_tables(&mut reader)?;
                compressed_block(&mut reader, &mut out, limit, &literals, &distances)?;
            }
            _ => return Err(DecodeError::Corrupt("deflate block type 3")),
        }
        if last == 1 {
            break;
        }
    }
    Ok((out, reader.next_byte_boundary()))
}

fn stored_block(
    reader: &mut BitReader<'_>,
    out: &mut Vec<u8>,
    limit: usize,
) -> Result<(), DecodeError> {
    reader.align_to_byte();
    let len = reader.bits(16)? as usize;
    let nlen = reader.bits(16)? as usize;
    if len != (!nlen & 0xffff) {
        return Err(DecodeError::Corrupt("stored block length check"));
    }
    if out.len() + len > limit {
        return Err(DecodeError::TooLarge);
    }
    out.reserve(len);
    for _ in 0..len {
        out.push(reader.aligned_byte()?);
    }
    Ok(())
}

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn compressed_block(
    reader: &mut BitReader<'_>,
    out: &mut Vec<u8>,
    limit: usize,
    literals: &Huffman,
    distances: &Huffman,
) -> Result<(), DecodeError> {
    loop {
        let symbol = literals.decode(reader)?;
        if symbol < 256 {
            if out.len() + 1 > limit {
                return Err(DecodeError::TooLarge);
            }
            out.push(symbol as u8);
            continue;
        }
        if symbol == 256 {
            return Ok(());
        }
        let index = (symbol - 257) as usize;
        if index >= LENGTH_BASE.len() {
            return Err(DecodeError::Corrupt("invalid length symbol"));
        }
        let length = LENGTH_BASE[index] as usize + reader.bits(LENGTH_EXTRA[index])? as usize;

        let distance_symbol = distances.decode(reader)? as usize;
        if distance_symbol >= DIST_BASE.len() {
            return Err(DecodeError::Corrupt("invalid distance symbol"));
        }
        let distance = DIST_BASE[distance_symbol] as usize
            + reader.bits(DIST_EXTRA[distance_symbol])? as usize;
        if distance > out.len() {
            return Err(DecodeError::Corrupt("distance before start of output"));
        }
        if out.len() + length > limit {
            return Err(DecodeError::TooLarge);
        }
        let start = out.len() - distance;
        out.reserve(length);
        for offset in 0..length {
            // Distances may overlap the bytes being written; copying one byte at
            // a time reproduces the LZ77 semantics.
            let byte = out[start + offset];
            out.push(byte);
        }
    }
}

fn fixed_tables() -> &'static (Huffman, Huffman) {
    static TABLES: OnceLock<(Huffman, Huffman)> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut literals = [0u8; 288];
        for (symbol, length) in literals.iter_mut().enumerate() {
            *length = match symbol {
                0..=143 => 8,
                144..=255 => 9,
                256..=279 => 7,
                _ => 8,
            };
        }
        let distances = [5u8; 32];
        (
            Huffman::new(&literals).expect("fixed literal table is valid"),
            Huffman::new(&distances).expect("fixed distance table is valid"),
        )
    })
}

fn dynamic_tables(reader: &mut BitReader<'_>) -> Result<(Huffman, Huffman), DecodeError> {
    let literal_count = reader.bits(5)? as usize + 257;
    let distance_count = reader.bits(5)? as usize + 1;
    let code_count = reader.bits(4)? as usize + 4;
    if literal_count > 286 || distance_count > 30 {
        return Err(DecodeError::Corrupt("bad dynamic block counts"));
    }
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut code_lengths = [0u8; 19];
    for &slot in ORDER.iter().take(code_count) {
        code_lengths[slot] = reader.bits(3)? as u8;
    }
    let code_table = Huffman::new(&code_lengths)?;

    let total = literal_count + distance_count;
    let mut lengths = vec![0u8; total];
    let mut index = 0;
    while index < total {
        match code_table.decode(reader)? {
            symbol @ 0..=15 => {
                lengths[index] = symbol as u8;
                index += 1;
            }
            16 => {
                if index == 0 {
                    return Err(DecodeError::Corrupt("length repeat with no previous code"));
                }
                let previous = lengths[index - 1];
                let repeat = 3 + reader.bits(2)? as usize;
                write_repeat(&mut lengths, &mut index, repeat, previous)?;
            }
            17 => {
                let repeat = 3 + reader.bits(3)? as usize;
                write_repeat(&mut lengths, &mut index, repeat, 0)?;
            }
            18 => {
                let repeat = 11 + reader.bits(7)? as usize;
                write_repeat(&mut lengths, &mut index, repeat, 0)?;
            }
            _ => return Err(DecodeError::Corrupt("bad code length symbol")),
        }
    }
    if lengths[256] == 0 {
        return Err(DecodeError::Corrupt("missing end-of-block code"));
    }
    let literals = Huffman::new(&lengths[..literal_count])?;
    let distances = Huffman::new(&lengths[literal_count..])?;
    Ok((literals, distances))
}

fn write_repeat(
    lengths: &mut [u8],
    index: &mut usize,
    repeat: usize,
    value: u8,
) -> Result<(), DecodeError> {
    if *index + repeat > lengths.len() {
        return Err(DecodeError::Corrupt("code length run overruns table"));
    }
    for _ in 0..repeat {
        lengths[*index] = value;
        *index += 1;
    }
    Ok(())
}

/// LSB-first bit reader with a small accumulator.
struct BitReader<'a> {
    data: &'a [u8],
    byte: usize,
    buffer: u64,
    count: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            byte: 0,
            buffer: 0,
            count: 0,
        }
    }

    fn bits(&mut self, wanted: u8) -> Result<u32, DecodeError> {
        if wanted == 0 {
            return Ok(0);
        }
        while self.count < wanted {
            if self.byte >= self.data.len() {
                return Err(DecodeError::Truncated);
            }
            self.buffer |= (self.data[self.byte] as u64) << self.count;
            self.byte += 1;
            self.count += 8;
        }
        let value = (self.buffer & ((1u64 << wanted) - 1)) as u32;
        self.buffer >>= wanted;
        self.count -= wanted;
        Ok(value)
    }

    fn align_to_byte(&mut self) {
        let drop = self.count % 8;
        self.buffer >>= drop;
        self.count -= drop;
    }

    fn aligned_byte(&mut self) -> Result<u8, DecodeError> {
        if self.count == 0 && self.byte < self.data.len() {
            let byte = self.data[self.byte];
            self.byte += 1;
            return Ok(byte);
        }
        if self.count >= 8 {
            let byte = (self.buffer & 0xff) as u8;
            self.buffer >>= 8;
            self.count -= 8;
            return Ok(byte);
        }
        Err(DecodeError::Truncated)
    }

    /// First input byte after the bits consumed so far, i.e. the start of any
    /// trailer that follows the deflate stream.
    fn next_byte_boundary(&self) -> usize {
        self.byte - (self.count as usize / 8)
    }
}

/// Canonical Huffman table: code counts per length plus symbols ordered by code.
struct Huffman {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Self, DecodeError> {
        let mut counts = [0u16; 16];
        for &length in lengths {
            if length > 15 {
                return Err(DecodeError::Corrupt("code length exceeds 15"));
            }
            counts[length as usize] += 1;
        }
        let mut left: i32 = 1;
        for length in 1..16 {
            left <<= 1;
            left -= counts[length] as i32;
            if left < 0 {
                return Err(DecodeError::Corrupt("over-subscribed huffman table"));
            }
        }
        let mut offsets = [0u16; 16];
        for length in 1..15 {
            offsets[length + 1] = offsets[length] + counts[length];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (symbol, &length) in lengths.iter().enumerate() {
            if length != 0 {
                let slot = &mut offsets[length as usize];
                symbols[*slot as usize] = symbol as u16;
                *slot += 1;
            }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, DecodeError> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for length in 1..16 {
            code |= reader.bits(1)? as i32;
            let count = self.counts[length] as i32;
            if code - first < count {
                let slot = index + (code - first);
                return self
                    .symbols
                    .get(slot as usize)
                    .copied()
                    .ok_or(DecodeError::Corrupt("huffman symbol out of range"));
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(DecodeError::Corrupt("invalid huffman code"))
    }
}

/// CRC-32 (IEEE 802.3, the gzip trailer checksum) with a lazily built table.
fn crc32(data: &[u8]) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (index, slot) in table.iter_mut().enumerate() {
            let mut value = index as u32;
            for _ in 0..8 {
                value = if value & 1 != 0 {
                    (value >> 1) ^ 0xedb8_8320
                } else {
                    value >> 1
                };
            }
            *slot = value;
        }
        table
    });
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc = table[((crc ^ byte as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

/// Adler-32 (the zlib trailer checksum), reduced in blocks so the modulo runs
/// once per 5552 bytes instead of once per byte.
fn adler32(data: &[u8]) -> u32 {
    const BASE: u32 = 65521;
    const BLOCK: usize = 5552; // largest n with 255n(n+1)/2 + (n+1)(BASE-1) < 2^32
    let (mut a, mut b) = (1u32, 0u32);
    for block in data.chunks(BLOCK) {
        for &byte in block {
            a += byte as u32;
            b += a;
        }
        a %= BASE;
        b %= BASE;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_hex(hex: &str) -> Vec<u8> {
        assert!(hex.len() % 2 == 0);
        (0..hex.len() / 2)
            .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).expect("hex"))
            .collect()
    }

    // Fixtures produced by CPython's zlib (gzip.compress / zlib.compress), so
    // the decoder is checked against a real encoder rather than itself.
    const SMALL_GZIP: &str = "1f8b08000000000002ffcb48cdc9c95748afca2c50482bcacf5528cfcc4b4dcf492c2ee6e502003838f2901b000000";
    const REPEAT_GZIP: &str = "1f8b08000000000002ff0bc94855282ccd4cce56482aca2fcf5348cbaf50c82acd2d2856c82f4b2d5228014ae72456552aa4e4a7eb29848c2a1e553caa78e828060014423c92de030000";
    const BINARY_GZIP: &str = "1f8b08000000000002ff010002fffda54dca182530bb1d6d132cded6237b2ed91e3f721fcb1971174494d6493c9d5c3460be31201e69fedaa0eee8b9997f5c7c2999fdafe593253cd654af4dfad71427a0aeb3fee9232f8af2211f9ee491c5b10becb5563bfc1e6f93427ecbc8fe2955e5cd8e46dc8ed4b7c2764d2a5a4d767706f85d8690024ad6bda3401be9c8cbccc935f6cd1f61226ae15338ae1a34004d33ba0d246ac04c81b1baf23e3bf9eef5f79f2b4934af87f5520b69b94b0d982e85bb55b672a872637acd7466fcb60e0e8ff18463b0e4b2ba29703474f064ac68f700f5b02b3dc666f45bdeaa2ccaedcd2b5157410e4dee4af2b34f430a073447de636c0e806c957ba684d6431fb5ead7424d09e15d024c5848f23d1fa6f7361d7f618d1532e70e20e2a6668de7f47e8467e546d53ec8e2a1257bdb256c9b3e4fbb498146ef7030cbf9537252dcceadd764b6a32fbb09adeae109c4a997203975352b878b145c8a42d884cf4cfda72d8e1d5dd92589082d852a7122873ee805add58942167a385286195c679f9c6994e45b8ab1098012070961f37de436ddfdc99d6e75af6547cfb11b42072482dc531c2bc3907c9617eb5e5089e40186baa8a57d119e6fb65d00abc32af38e667f022e872d49cc15c90b999b772b4fc7a6fd4c914a16db4708752b0f1544b835c0e719097dfa8701e9232f21f2812687786976ebfcc327f5931765274ba9829b4406af49285a00020000";
    const EMPTY_GZIP: &str = "1f8b08000000000002ff03000000000000000000";
    const MULTI_GZIP: &str = "1f8b08000000000002ff4bcb2c2a2ed1cd4dcd4d4a2daa01007f35e6280d0000001f8b08000000000002ff2b4e4dcecf4bd1cd4dcd4d4a2d0200e4152dfe0d000000";
    const STORED_GZIP: &str = "1f8b08000000000004ff011f00e0ff73746f72656420626c6f636b20636f6e74656e742031323334353637383930f0b100951f000000";
    const BAD_CRC_GZIP: &str =
        "1f8b08000000000002ff4b2e4a5648ce484dce562848acccc94f4c010024ddba5111000000";
    const TRUNCATED_GZIP: &str = "1f8b08000000000002ff2b292acd4b4e2cc9cc";
    const ZLIB_DEFLATE: &str = "78daabcac94c52282f4a2c28484d512848acccc94f4c0100520207cf";
    const RAW_DEFLATE: &str = "2b4a2c5748494dcb492c49552848acccc94f4c0100";
    // 200_000 bytes of b"abcdefghij" repeated, compressed by gzip at level 9.
    const BIG_GZIP: &str = "1f8b08000000000002ffedc6490100200800b0ac7820da3f801508b0bd1663ae9da7ee0b3333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333333336bee03ee1cf148400d0300";

    #[test]
    fn gzip_body_decodes_to_payload() {
        let body = decode_gzip(&from_hex(SMALL_GZIP), MAX_DECODED_BODY).unwrap();
        assert_eq!(body, b"hello gzip from wineglass\r\n");
    }

    #[test]
    fn gzip_decodes_dynamic_and_stored_blocks() {
        let repeated = decode_gzip(&from_hex(REPEAT_GZIP), MAX_DECODED_BODY).unwrap();
        let want = (b"The quick brown fox jumps over the lazy dog. ".repeat(22))[..990].to_vec();
        assert_eq!(repeated, want);

        let stored = decode_gzip(&from_hex(STORED_GZIP), MAX_DECODED_BODY).unwrap();
        assert_eq!(stored, b"stored block content 1234567890");

        let empty = decode_gzip(&from_hex(EMPTY_GZIP), MAX_DECODED_BODY).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn gzip_decodes_binary_payloads_and_concatenated_members() {
        let binary = decode_gzip(&from_hex(BINARY_GZIP), MAX_DECODED_BODY).unwrap();
        assert_eq!(binary.len(), 512);
        // The stream starts with a stored block (01 00 02 ff fd), so the first
        // payload bytes follow that 5-byte header.
        assert_eq!(
            &binary[..8],
            &[0xa5, 0x4d, 0xca, 0x18, 0x25, 0x30, 0xbb, 0x1d]
        );

        let multi = decode_gzip(&from_hex(MULTI_GZIP), MAX_DECODED_BODY).unwrap();
        assert_eq!(multi, b"first-member|second-member");
    }

    #[test]
    fn gzip_rejects_corrupt_truncated_and_mislabeled_bodies() {
        assert_eq!(
            decode_gzip(&from_hex(BAD_CRC_GZIP), MAX_DECODED_BODY).unwrap_err(),
            DecodeError::Corrupt("gzip crc32 mismatch")
        );
        assert_eq!(
            decode_gzip(&from_hex(TRUNCATED_GZIP), MAX_DECODED_BODY).unwrap_err(),
            DecodeError::Truncated
        );
        assert_eq!(
            decode_gzip(b"not gzip at all", MAX_DECODED_BODY).unwrap_err(),
            DecodeError::Corrupt("gzip magic")
        );
        assert_eq!(
            decode_gzip(b"\x1f\x8b", MAX_DECODED_BODY).unwrap_err(),
            DecodeError::Truncated
        );
    }

    #[test]
    fn gzip_output_is_bounded() {
        assert_eq!(
            decode_gzip(&from_hex(BIG_GZIP), 199_999).unwrap_err(),
            DecodeError::TooLarge
        );
        let big = decode_gzip(&from_hex(BIG_GZIP), 200_000).unwrap();
        assert_eq!(big.len(), 200_000);
        assert_eq!(&big[..10], b"abcdefghij");
        assert_eq!(&big[199_990..], b"abcdefghij");
    }

    #[test]
    fn zlib_preset_dictionary_is_reported_not_guessed() {
        // 0x78 0x3f is a legal zlib header with FDICT set; the dictionary id
        // follows the header and the body needs it, which we cannot honour.
        let mut data = from_hex(ZLIB_DEFLATE);
        data[1] |= 0x20;
        // Re-balance the header checksum so FDICT is the only problem.
        for flg in 0u8..=255 {
            if flg & 0x20 != 0 && ((0x78u16) << 8 | flg as u16) % 31 == 0 {
                data[1] = flg;
                break;
            }
        }
        assert_eq!(
            decode_zlib(&data, MAX_DECODED_BODY).unwrap_err(),
            DecodeError::Unsupported("zlib preset dictionary".into())
        );
    }

    #[test]
    fn zlib_and_raw_deflate_bodies_decode() {
        assert_eq!(
            decode_zlib(&from_hex(ZLIB_DEFLATE), MAX_DECODED_BODY).unwrap(),
            b"zlib wrapped payload"
        );
        assert_eq!(
            decode_deflate(&from_hex(RAW_DEFLATE), MAX_DECODED_BODY).unwrap(),
            b"raw deflate payload"
        );
    }

    #[test]
    fn response_body_is_replaced_and_headers_fixed_up() {
        let mut headers = HashMap::from([
            ("Content-Encoding".to_string(), "gzip".to_string()),
            ("Content-Length".to_string(), "63".to_string()),
            ("content-type".to_string(), "text/plain".to_string()),
        ]);
        let mut body = from_hex(SMALL_GZIP);
        let compressed = body.len();
        assert!(decode_response(&mut headers, &mut body).unwrap());
        assert_eq!(body, b"hello gzip from wineglass\r\n");
        assert!(!headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("content-encoding")));
        assert_eq!(headers["Content-Length"], body.len().to_string());
        assert_ne!(compressed, body.len());
        assert_eq!(headers["content-type"], "text/plain");
    }

    #[test]
    fn identity_and_unknown_encodings_are_left_alone() {
        let mut headers = HashMap::from([("content-type".to_string(), "text/plain".to_string())]);
        let mut body = b"plain body".to_vec();
        assert!(!decode_response(&mut headers, &mut body).unwrap());
        assert_eq!(body, b"plain body");

        let mut headers = HashMap::from([("content-encoding".to_string(), "br".to_string())]);
        let mut body = b"brotli body".to_vec();
        assert_eq!(
            decode_response(&mut headers, &mut body).unwrap_err(),
            DecodeError::Unsupported("br".to_string())
        );
        assert_eq!(body, b"brotli body");
        assert_eq!(headers["content-encoding"], "br");
    }

    #[test]
    fn corrupt_body_is_not_applied() {
        let mut headers = HashMap::from([("content-encoding".to_string(), "gzip".to_string())]);
        let mut body = from_hex(BAD_CRC_GZIP);
        let before = body.clone();
        assert!(decode_response(&mut headers, &mut body).is_err());
        assert_eq!(body, before);
        assert_eq!(headers["content-encoding"], "gzip");
    }

    #[test]
    fn deflate_falls_back_to_raw_stream() {
        let mut headers = HashMap::from([("content-encoding".to_string(), "deflate".to_string())]);
        let mut body = from_hex(RAW_DEFLATE);
        assert!(decode_response(&mut headers, &mut body).unwrap());
        assert_eq!(body, b"raw deflate payload");
    }
}
