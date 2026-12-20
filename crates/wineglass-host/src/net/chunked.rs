//! Strict decoder for the HTTP/1.1 chunked transfer coding (RFC 9112 §7.1).
//!
//! The mediated guest HTTP path receives a whole response buffer from the
//! transport and has to hand the guest a plain body. Chunk framing cannot be
//! trusted, so decoding is bounded and fallible instead of best-effort:
//!
//! - chunk sizes may carry extension parameters (`1a;name=value`) and are
//!   parsed as hexadecimal with an explicit overflow check;
//! - every chunk must be followed by CRLF, and the terminating zero chunk must
//!   be followed by a CRLF-terminated (possibly empty) trailer section;
//! - the decoded body is capped, and a truncated or malformed buffer is an
//!   error rather than a silently short body.
//!
//! Callers that already know the message is chunked use [`decode`]; callers
//! holding a raw `Transfer-Encoding` header value use [`is_chunked`] first,
//! which requires `chunked` to be the final coding as the specification does.

use std::fmt;

/// Default ceiling for one decoded body, matching the mediated response limit.
pub const DEFAULT_MAX_BODY: usize = 8 * 1024 * 1024;

/// Trailer sections are metadata, not payload; keep them small.
const MAX_TRAILER_BYTES: usize = 8 * 1024;
/// A chunk-size line longer than this is not a size line.
const MAX_SIZE_LINE: usize = 256;

/// A decoded chunked body plus the framing it consumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decoded {
    /// Concatenated chunk data.
    pub body: Vec<u8>,
    /// Bytes of the input that formed the coding, including trailers. Any
    /// remainder is the next pipelined response on the connection.
    pub consumed: usize,
    /// Trailer fields, names lowercased, values trimmed.
    pub trailers: Vec<(String, String)>,
}

/// Why a chunked body could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// No chunk-size line, or a size line that is not hexadecimal.
    InvalidSizeLine,
    /// The size did not fit the platform's address space.
    SizeOverflow,
    /// A chunk declared more data than the buffer holds.
    TruncatedChunk,
    /// Chunk data was not followed by CRLF.
    MissingChunkTerminator,
    /// The zero chunk was not followed by a complete trailer section.
    TruncatedTrailers,
    /// A trailer line was not a `name:value` field or exceeded the trailer cap.
    InvalidTrailer,
    /// The decoded body would exceed the caller's ceiling.
    BodyTooLarge,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidSizeLine => "invalid chunk size line",
            Self::SizeOverflow => "chunk size overflow",
            Self::TruncatedChunk => "truncated chunk data",
            Self::MissingChunkTerminator => "chunk data not terminated by CRLF",
            Self::TruncatedTrailers => "truncated chunked trailer section",
            Self::InvalidTrailer => "invalid chunked trailer field",
            Self::BodyTooLarge => "chunked body exceeded size limit",
        };
        f.write_str(message)
    }
}

impl std::error::Error for DecodeError {}

/// True when a `Transfer-Encoding` header value ends with the `chunked`
/// coding. Earlier codings (for example `gzip, chunked`) are permitted because
/// they are applied to the body before chunking; `identity, chunked` and bare
/// `chunked` are the common shapes in the wild.
pub fn is_chunked(transfer_encoding: &str) -> bool {
    transfer_encoding
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .last()
        .is_some_and(|token| token.eq_ignore_ascii_case("chunked"))
}

/// Decodes a complete chunked body, rejecting anything malformed.
///
/// `max_body` caps the decoded payload; use [`DEFAULT_MAX_BODY`] unless the
/// caller has a tighter limit.
pub fn decode(raw: &[u8], max_body: usize) -> Result<Decoded, DecodeError> {
    let mut offset = 0usize;
    let mut body = Vec::new();
    loop {
        let line = size_line(raw, offset)?;
        let size = parse_size(line)?;
        offset = offset + line.len() + 2;

        if size == 0 {
            let (trailers, consumed) = trailers(raw, offset)?;
            return Ok(Decoded {
                body,
                consumed,
                trailers,
            });
        }

        let end = offset.checked_add(size).ok_or(DecodeError::SizeOverflow)?;
        if raw.len() < end {
            return Err(DecodeError::TruncatedChunk);
        }
        if body.len().saturating_add(size) > max_body {
            return Err(DecodeError::BodyTooLarge);
        }
        body.extend_from_slice(&raw[offset..end]);
        offset = end;

        match raw.get(offset..offset + 2) {
            Some(b"\r\n") => offset += 2,
            None if raw.len() == offset => return Err(DecodeError::TruncatedChunk),
            _ => return Err(DecodeError::MissingChunkTerminator),
        }
    }
}

/// The chunk-size line starting at `offset`, without its CRLF.
fn size_line(raw: &[u8], offset: usize) -> Result<&[u8], DecodeError> {
    let rest = raw.get(offset..).ok_or(DecodeError::TruncatedChunk)?;
    let len = find(rest, b"\r\n")
        .filter(|len| *len <= MAX_SIZE_LINE)
        .ok_or(DecodeError::InvalidSizeLine)?;
    Ok(&rest[..len])
}

/// Parses `1f`, `1F;ext=1` and similar into a byte count.
fn parse_size(line: &[u8]) -> Result<usize, DecodeError> {
    let digits = match line.iter().position(|b| *b == b';') {
        Some(at) => &line[..at],
        None => line,
    };
    let digits = trim_ascii_whitespace(digits);
    if digits.is_empty() || digits.len() > 16 || !digits.iter().all(u8::is_ascii_hexdigit) {
        return Err(DecodeError::InvalidSizeLine);
    }
    // Every byte is a hex digit, so only overflow can fail.
    let text = std::str::from_utf8(digits).map_err(|_| DecodeError::InvalidSizeLine)?;
    usize::from_str_radix(text, 16).map_err(|_| DecodeError::SizeOverflow)
}

/// Parses the trailer section after the zero chunk and returns it with the
/// input offset just past the empty line that ends it.
fn trailers(raw: &[u8], offset: usize) -> Result<(Vec<(String, String)>, usize), DecodeError> {
    let mut fields = Vec::new();
    let mut offset = offset;
    let mut budget = MAX_TRAILER_BYTES;
    loop {
        let rest = raw.get(offset..).ok_or(DecodeError::TruncatedTrailers)?;
        let len = find(rest, b"\r\n").ok_or(DecodeError::TruncatedTrailers)?;
        let line = &rest[..len];
        if line.is_empty() {
            return Ok((fields, offset + 2));
        }
        budget = budget
            .checked_sub(len + 2)
            .ok_or(DecodeError::InvalidTrailer)?;
        let (name, value) = split_field(line).ok_or(DecodeError::InvalidTrailer)?;
        fields.push((name, value));
        offset += len + 2;
    }
}

/// Splits a trailer `name:value` field, lowercasing the name and trimming the
/// value, or returns `None` when the line is not a valid field.
fn split_field(line: &[u8]) -> Option<(String, String)> {
    let at = line.iter().position(|b| *b == b':')?;
    let (name, value) = (&line[..at], &line[at + 1..]);
    if name.is_empty() || !name.iter().all(|b| is_token_byte(*b)) {
        return None;
    }
    let name = std::str::from_utf8(name).ok()?.to_ascii_lowercase();
    let value = String::from_utf8_lossy(trim_ascii_whitespace(value)).into_owned();
    Some((name, value))
}

/// RFC 9110 `tchar`.
fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|at| at + 1)
        .unwrap_or(start);
    &bytes[start..end]
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoded(raw: &[u8]) -> Vec<u8> {
        decode(raw, DEFAULT_MAX_BODY)
            .expect("valid chunked body")
            .body
    }

    #[test]
    fn decodes_multiple_chunks_and_reports_consumed_bytes() {
        let raw = b"5\r\nhello\r\n7\r\n, world\r\n0\r\n\r\n";
        let out = decode(raw, DEFAULT_MAX_BODY).unwrap();
        assert_eq!(out.body, b"hello, world");
        assert_eq!(out.consumed, raw.len());
        assert!(out.trailers.is_empty());
    }

    #[test]
    fn accepts_chunk_extensions_and_mixed_case_hex() {
        let raw = b"B;name=value\r\nhello world\r\n3;a=b;c\r\n!!!\r\n0\r\n\r\n";
        assert_eq!(decoded(raw), b"hello world!!!");
    }

    #[test]
    fn parses_trailers_and_stops_before_pipelined_bytes() {
        let raw = b"4\r\nbody\r\n0\r\nX-Checksum:  abc \r\nX-Empty:\r\n\r\nHTTP/1.1 200 OK\r\n";
        let out = decode(raw, DEFAULT_MAX_BODY).unwrap();
        assert_eq!(out.body, b"body");
        assert_eq!(
            out.trailers,
            vec![
                ("x-checksum".to_string(), "abc".to_string()),
                ("x-empty".to_string(), String::new()),
            ]
        );
        assert_eq!(&raw[out.consumed..], b"HTTP/1.1 200 OK\r\n");
    }

    #[test]
    fn zero_length_body_is_a_complete_message() {
        let out = decode(b"0\r\n\r\n", DEFAULT_MAX_BODY).unwrap();
        assert!(out.body.is_empty());
        assert_eq!(out.consumed, 5);
    }

    #[test]
    fn rejects_malformed_size_lines() {
        for raw in [
            &b""[..],
            b"\r\n",
            b"zz\r\n",
            b"-5\r\nhello\r\n",
            b"5x\r\nhello\r\n",
            b"5",
            b"11111111111111111\r\n",
        ] {
            assert!(
                matches!(
                    decode(raw, DEFAULT_MAX_BODY),
                    Err(DecodeError::InvalidSizeLine | DecodeError::SizeOverflow)
                ),
                "accepted {raw:?}"
            );
        }
    }

    #[test]
    fn rejects_truncated_and_unterminated_chunks() {
        assert_eq!(
            decode(b"5\r\nhell", DEFAULT_MAX_BODY),
            Err(DecodeError::TruncatedChunk)
        );
        assert_eq!(
            decode(b"5\r\nhello", DEFAULT_MAX_BODY),
            Err(DecodeError::TruncatedChunk)
        );
        assert_eq!(
            decode(b"5\r\nhelloXX", DEFAULT_MAX_BODY),
            Err(DecodeError::MissingChunkTerminator)
        );
        assert_eq!(
            decode(b"0\r\nX-Trailer: value\r\n", DEFAULT_MAX_BODY),
            Err(DecodeError::TruncatedTrailers)
        );
        assert_eq!(
            decode(b"0\r\nnot-a-field\r\n\r\n", DEFAULT_MAX_BODY),
            Err(DecodeError::InvalidTrailer)
        );
    }

    #[test]
    fn enforces_the_body_ceiling_before_allocating() {
        let raw = b"5\r\nhello\r\n5\r\nworld\r\n0\r\n\r\n";
        assert_eq!(decode(raw, 9), Err(DecodeError::BodyTooLarge));
        assert_eq!(decode(raw, 10).unwrap().body, b"helloworld");
    }

    #[test]
    fn transfer_encoding_header_must_end_with_chunked() {
        for value in ["chunked", "Chunked", "gzip, chunked", " chunked "] {
            assert!(is_chunked(value), "rejected {value:?}");
        }
        for value in ["", "identity", "chunked, gzip", "chunkedfoo", "x-chunked"] {
            assert!(!is_chunked(value), "accepted {value:?}");
        }
    }
}
