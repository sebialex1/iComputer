//! Server Name Indication agreement between the URL hostname and the name the
//! Android TLS client presents.
//!
//! Android has no OS curl, so HTTPS is completed in-process by the rustls hop
//! in `https_tls`, which dials a pinned address the host resolver already
//! authorized. Pinning the route moved the only identity signal that reaches
//! the server into the TLS handshake: a virtual host decides which certificate
//! to serve, and which site to answer for, from the SNI it receives. A client
//! that connects to the right address under the wrong name would either fail
//! verification or quietly talk to a different site.
//!
//! Two independent facts are checked here, and both must agree with the
//! hostname the guest asked for:
//!
//! - the name the TLS stack claims for the connection (`verify`), and
//! - the name that actually reached the wire (`verify_client_hello`), read back
//!   out of the ClientHello bytes by the parser below. `RecordedHello` wraps a
//!   transport so the handshake's own bytes are what gets checked.
//!
//! Comparison is the DNS one: ASCII case-insensitive, one trailing root dot
//! ignored. An address literal is not a name, so RFC 6066 section 3 forbids
//! putting one in the extension; for an address the correct presentation is no
//! SNI at all, and that is what verification requires.
//!
//! The checks are pure functions of their arguments: no clock, no global state,
//! no socket of their own, so the same code runs in unit tests on any target.

use std::io::{Read, Write};
use std::net::IpAddr;

/// Longest presentation form of a DNS name accepted for the extension.
const MAX_NAME: usize = 253;
/// ClientHello flights are small; anything larger is not a hello we sent.
const MAX_FLIGHT: usize = 64 * 1024;

const RECORD_HANDSHAKE: u8 = 22;
const HANDSHAKE_CLIENT_HELLO: u8 = 1;
const EXTENSION_SERVER_NAME: u16 = 0x0000;
const NAME_TYPE_HOST: u8 = 0;

/// Why a name could not be used, or why a presented name did not agree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SniError {
    /// No name was supplied where one is required.
    Empty,
    /// The name is longer than the extension or a DNS name may be.
    TooLong(usize),
    /// The name is not ASCII; every legal DNS name is.
    NotAscii,
    /// The name carries a control character or a space.
    ControlCharacter,
    /// The bytes are not the start of a TLS handshake flight.
    NotClientHello,
    /// The bytes end before the structure they announce does.
    Truncated,
    /// The structure is present but internally inconsistent.
    Malformed(&'static str),
    /// The presented name is not the requested one.
    Mismatch {
        requested: String,
        presented: Option<String>,
    },
}

impl std::fmt::Display for SniError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "SNI check: empty hostname"),
            Self::TooLong(len) => write!(f, "SNI check: hostname is {len} bytes"),
            Self::NotAscii => write!(f, "SNI check: hostname is not ASCII"),
            Self::ControlCharacter => write!(f, "SNI check: hostname has a control character"),
            Self::NotClientHello => write!(f, "SNI check: bytes are not a TLS ClientHello"),
            Self::Truncated => write!(f, "SNI check: ClientHello is truncated"),
            Self::Malformed(what) => write!(f, "SNI check: malformed ClientHello: {what}"),
            Self::Mismatch {
                requested,
                presented,
            } => match presented {
                Some(name) => write!(f, "SNI check: requested {requested}, presented {name}"),
                None => write!(f, "SNI check: requested {requested}, presented no name"),
            },
        }
    }
}

/// The DNS name that must appear in the extension for `requested`, or `None`
/// when `requested` is an address literal and the extension must be absent.
///
/// The result is the comparison form: ASCII lowercase, no trailing root dot.
pub fn expected_name(requested: &str) -> Result<Option<String>, SniError> {
    if is_address_literal(requested) {
        return Ok(None);
    }
    fold_name(requested).map(Some)
}

/// Whether a requested host is an address literal rather than a name.
///
/// The URL parser renders an IPv6 host without its brackets, but a caller may
/// hand over the bracketed spelling, and both mean the same address.
fn is_address_literal(host: &str) -> bool {
    let bare = host
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<IpAddr>().is_ok()
}

/// The comparison form of a DNS name: ASCII lowercase, one trailing root dot
/// dropped. Whether an address literal is acceptable is a question for
/// `expected_name` and `verify`, not for this fold.
fn fold_name(name: &str) -> Result<String, SniError> {
    let trimmed = name.strip_suffix('.').unwrap_or(name);
    if trimmed.is_empty() {
        return Err(SniError::Empty);
    }
    if !trimmed.is_ascii() {
        return Err(SniError::NotAscii);
    }
    if trimmed.bytes().any(|byte| byte <= b' ' || byte == 0x7f) {
        return Err(SniError::ControlCharacter);
    }
    if trimmed.len() > MAX_NAME {
        return Err(SniError::TooLong(trimmed.len()));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Check a name the TLS stack reports against the requested hostname.
///
/// `presented` is the name the stack says it uses for this connection, whether
/// read from the client configuration or from the finished connection. `None`
/// means it sends no extension, which is correct exactly when the request was
/// for an address literal.
pub fn verify(requested: &str, presented: Option<&str>) -> Result<(), SniError> {
    let expected = expected_name(requested)?;
    let presented = match presented {
        // A name that cannot be folded, including an address literal, is not a
        // name this connection was allowed to present.
        Some(name) => Some(fold_name(name).map_err(|_| SniError::Mismatch {
            requested: requested.to_owned(),
            presented: Some(name.to_owned()),
        })?),
        None => None,
    };
    if expected == presented {
        return Ok(());
    }
    Err(SniError::Mismatch {
        requested: requested.to_owned(),
        presented,
    })
}

/// The hostname carried by the server_name extension of a ClientHello flight,
/// or `None` when the extension (or the host_name entry) is absent.
///
/// `flight` is the start of a TLS stream as the client sent it: one or more
/// handshake records that together hold the ClientHello. Only the first
/// handshake message is parsed; nothing after it is read.
pub fn client_hello_name(flight: &[u8]) -> Result<Option<String>, SniError> {
    let mut message = Vec::new();
    let mut rest = flight;
    while !rest.is_empty() {
        if rest.len() < 5 {
            return Err(SniError::Truncated);
        }
        if rest[0] != RECORD_HANDSHAKE {
            return Err(SniError::NotClientHello);
        }
        let length = usize::from(u16::from_be_bytes([rest[3], rest[4]]));
        let end = 5 + length;
        let body = rest.get(5..end).ok_or(SniError::Truncated)?;
        message.extend_from_slice(body);
        if message.len() > MAX_FLIGHT {
            return Err(SniError::Malformed("oversized handshake flight"));
        }
        rest = &rest[end..];
        if message.len() >= 4 {
            if message[0] != HANDSHAKE_CLIENT_HELLO {
                return Err(SniError::NotClientHello);
            }
            let announced = usize::from(message[1]) << 16
                | usize::from(message[2]) << 8
                | usize::from(message[3]);
            if message.len() >= 4 + announced {
                if announced > MAX_FLIGHT {
                    return Err(SniError::Malformed("oversized ClientHello"));
                }
                return parse_client_hello(&message[4..4 + announced]);
            }
        }
    }
    Err(SniError::Truncated)
}

/// Check the name on the wire against the requested hostname.
///
/// This is the end-to-end check: it fails when the client sent a name the
/// server was not asked to answer for, and when it sent no name for a hostname
/// that needed one.
pub fn verify_client_hello(requested: &str, flight: &[u8]) -> Result<(), SniError> {
    verify(requested, client_hello_name(flight)?.as_deref())
}

/// A transport wrapper that keeps the first bytes the client writes, so the
/// handshake's own ClientHello can be checked instead of trusting that the
/// configuration produced it.
///
/// The capture is passive: every byte is handed to the wrapped transport
/// unchanged and the return value is the transport's own, so a short write is
/// short for the caller too. Recording stops as soon as the ClientHello parses,
/// which keeps the buffer bounded and keeps application data out of it.
pub struct RecordedHello<W> {
    inner: W,
    seen: Vec<u8>,
}

impl<W> RecordedHello<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            seen: Vec::new(),
        }
    }

    /// The bytes written so far that belong to the handshake.
    pub fn recorded(&self) -> &[u8] {
        &self.seen
    }

    /// The hostname the handshake presented, or `None` if it presented none.
    /// `Truncated` while the ClientHello is still incomplete.
    pub fn name(&self) -> Result<Option<String>, SniError> {
        client_hello_name(&self.seen)
    }

    /// Check what was actually written against the requested hostname.
    pub fn verify(&self, requested: &str) -> Result<(), SniError> {
        verify_client_hello(requested, &self.seen)
    }

    pub fn into_inner(self) -> W {
        self.inner
    }

    fn capture(&mut self, written: &[u8]) {
        if self.seen.len() >= MAX_FLIGHT {
            return;
        }
        // Anything that is not "still truncated" means the hello is complete,
        // so later writes are not part of it.
        if !matches!(client_hello_name(&self.seen), Err(SniError::Truncated)) {
            return;
        }
        let room = MAX_FLIGHT - self.seen.len();
        let take = room.min(written.len());
        self.seen.extend_from_slice(&written[..take]);
    }
}

impl<W: Read> Read for RecordedHello<W> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl<W: Write> Write for RecordedHello<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.capture(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Walk the ClientHello body to its extension block and read the host_name
/// entry. Every length is bounds-checked against the bytes actually present, so
/// a truncated or hostile hello is an error rather than a panic.
fn parse_client_hello(body: &[u8]) -> Result<Option<String>, SniError> {
    let mut cursor = Cursor::new(body);
    let _legacy_version = cursor.take(2)?;
    let _random = cursor.take(32)?;
    let session_id = usize::from(cursor.u8()?);
    let _session = cursor.take(session_id)?;
    let suites = usize::from(cursor.u16()?);
    if suites % 2 != 0 {
        return Err(SniError::Malformed("odd cipher suite length"));
    }
    let _suites = cursor.take(suites)?;
    let compression = usize::from(cursor.u8()?);
    let _compression = cursor.take(compression)?;
    if cursor.remaining() == 0 {
        // A ClientHello may legally stop before the extension block.
        return Ok(None);
    }
    let extensions_len = usize::from(cursor.u16()?);
    let extensions = cursor.take(extensions_len)?;
    let mut extensions = Cursor::new(extensions);
    while extensions.remaining() > 0 {
        let kind = extensions.u16()?;
        let length = usize::from(extensions.u16()?);
        let data = extensions.take(length)?;
        if kind != EXTENSION_SERVER_NAME {
            continue;
        }
        let mut names = Cursor::new(data);
        let list_len = usize::from(names.u16()?);
        let mut listed = Cursor::new(names.take(list_len)?);
        while listed.remaining() > 0 {
            let name_type = listed.u8()?;
            let name_len = usize::from(listed.u16()?);
            let name = listed.take(name_len)?;
            if name_type != NAME_TYPE_HOST {
                continue;
            }
            return host_name(name).map(Some);
        }
    }
    Ok(None)
}

/// Turn the raw bytes of a host_name entry into the comparison form. The
/// agreement rules, including the ban on address literals, are decided by
/// `verify`.
fn host_name(raw: &[u8]) -> Result<String, SniError> {
    let name =
        std::str::from_utf8(raw).map_err(|_| SniError::Malformed("server name is not UTF-8"))?;
    fold_name(name).map_err(|error| match error {
        SniError::Empty => SniError::Malformed("server name is empty"),
        other => other,
    })
}

/// Bounds-checked reader over a borrowed byte range.
struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len() - self.at
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], SniError> {
        let end = self.at.checked_add(count).ok_or(SniError::Truncated)?;
        let range = self.bytes.get(self.at..end).ok_or(SniError::Truncated)?;
        self.at = end;
        Ok(range)
    }

    fn u8(&mut self) -> Result<u8, SniError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, SniError> {
        let raw = self.take(2)?;
        Ok(u16::from_be_bytes([raw[0], raw[1]]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real ClientHello, TLS 1.2 shape, captured from OpenSSL 4.1.1 with
    /// `-servername www.cloudflare.com`: one handshake record of 215 bytes,
    /// ending in the server_name extension (type 0x0000, host_name,
    /// "www.cloudflare.com"). Not synthesised: this is what another stack put
    /// on the wire.
    const OPENSSL_HELLO: &str = concat!(
        "16030100d7010000d30303fe3909b02a2980dcef0b9c83ca341cd9c61b994fca11a4d46f24b1",
        "469a7739c0000036c02cc030009fcca9cca8ccaac02bc02f009ec024c028006bc023c0270067",
        "c00ac0140039c009c0130033009d009c003d003c0035002f01000074ff01000100000b000201",
        "00000a0010000e001d0017001e0018001901000101002300000016000000170000000d002a00",
        "28040305030603080708080809080a080b080408050806040105010601030303010302040205",
        "0206020000001700150000127777772e636c6f7564666c6172652e636f6d",
    );

    fn hex(text: &str) -> Vec<u8> {
        assert!(text.len() % 2 == 0);
        (0..text.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex digit"))
            .collect()
    }

    #[test]
    fn real_client_hello_yields_the_name_openssl_was_given() {
        let flight = hex(OPENSSL_HELLO);
        assert_eq!(flight.len(), 220);
        assert_eq!(
            client_hello_name(&flight).unwrap().as_deref(),
            Some("www.cloudflare.com")
        );
        verify_client_hello("www.cloudflare.com", &flight).unwrap();
    }

    #[test]
    fn real_client_hello_rejects_another_hostname() {
        let flight = hex(OPENSSL_HELLO);
        let error = verify_client_hello("example.com", &flight).unwrap_err();
        assert_eq!(
            error,
            SniError::Mismatch {
                requested: "example.com".into(),
                presented: Some("www.cloudflare.com".into()),
            }
        );
        assert!(error.to_string().contains("requested example.com"));
    }

    #[test]
    fn comparison_ignores_case_and_root_dot() {
        let flight = hex(OPENSSL_HELLO);
        verify_client_hello("WWW.Cloudflare.COM.", &flight).unwrap();
        assert_eq!(
            expected_name("Example.COM.").unwrap().as_deref(),
            Some("example.com")
        );
        verify("example.com", Some("EXAMPLE.COM")).unwrap();
    }

    #[test]
    fn address_literals_expect_no_extension() {
        assert_eq!(expected_name("93.184.215.14").unwrap(), None);
        assert_eq!(
            expected_name("2606:2800:21f:cb07:6820:80da:af6b:8b2c").unwrap(),
            None
        );
        assert_eq!(
            expected_name("[2606:2800:21f:cb07:6820:80da:af6b:8b2c]").unwrap(),
            None
        );
        // Correct: no name presented for an address.
        verify("93.184.215.14", None).unwrap();
        // Wrong in both directions: an address is not a name to present, and a
        // name-less connection cannot serve a hostname.
        assert_eq!(
            verify("93.184.215.14", Some("93.184.215.14")),
            Err(SniError::Mismatch {
                requested: "93.184.215.14".into(),
                presented: Some("93.184.215.14".into()),
            })
        );
        assert!(matches!(
            verify("example.com", None),
            Err(SniError::Mismatch {
                presented: None,
                ..
            })
        ));
    }

    #[test]
    fn bad_requested_names_are_rejected() {
        assert_eq!(expected_name(""), Err(SniError::Empty));
        assert_eq!(expected_name("."), Err(SniError::Empty));
        assert_eq!(
            expected_name("exa mple.com"),
            Err(SniError::ControlCharacter)
        );
        assert_eq!(expected_name("exämple.com"), Err(SniError::NotAscii));
        let long = "a".repeat(254);
        assert_eq!(expected_name(&long), Err(SniError::TooLong(254)));
        assert_eq!(
            expected_name(&"a".repeat(253)).unwrap().map(|n| n.len()),
            Some(253)
        );
    }

    #[test]
    fn short_and_foreign_bytes_are_rejected_not_parsed() {
        let flight = hex(OPENSSL_HELLO);
        assert_eq!(client_hello_name(&flight[..4]), Err(SniError::Truncated));
        assert_eq!(client_hello_name(&flight[..60]), Err(SniError::Truncated));
        assert_eq!(
            client_hello_name(b"HTTP/1.1 200 OK\r\n"),
            Err(SniError::NotClientHello)
        );
        let mut alert = flight.clone();
        alert[0] = 21;
        assert_eq!(client_hello_name(&alert), Err(SniError::NotClientHello));
        let mut server_hello = flight;
        server_hello[5] = 2;
        assert_eq!(
            client_hello_name(&server_hello),
            Err(SniError::NotClientHello)
        );
    }

    #[test]
    fn hello_without_the_extension_reports_no_name() {
        // ClientHello body: version, random, empty session, one suite, null
        // compression, empty extension block. Legal, and sends no SNI.
        let mut body = vec![0x03, 0x03];
        body.extend_from_slice(&[0u8; 32]);
        body.push(0);
        body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]);
        body.extend_from_slice(&[0x01, 0x00]);
        body.extend_from_slice(&[0x00, 0x00]);
        let mut message = vec![HANDSHAKE_CLIENT_HELLO];
        message.extend_from_slice(&[
            (body.len() >> 16) as u8,
            (body.len() >> 8) as u8,
            body.len() as u8,
        ]);
        message.extend_from_slice(&body);
        let mut record = vec![RECORD_HANDSHAKE, 0x03, 0x01];
        record.extend_from_slice(&[(message.len() >> 8) as u8, message.len() as u8]);
        record.extend_from_slice(&message);

        assert_eq!(client_hello_name(&record).unwrap(), None);
        assert!(matches!(
            verify_client_hello("example.com", &record),
            Err(SniError::Mismatch {
                presented: None,
                ..
            })
        ));
        verify_client_hello("127.0.0.1", &record).unwrap();
    }

    /// A structurally valid ClientHello carrying exactly `extensions`.
    fn synthetic_hello(extensions: &[u8]) -> Vec<u8> {
        let mut body = vec![0x03, 0x03];
        body.extend_from_slice(&[0u8; 32]);
        body.push(0);
        body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]);
        body.extend_from_slice(&[0x01, 0x00]);
        body.extend_from_slice(&(extensions.len() as u16).to_be_bytes());
        body.extend_from_slice(extensions);
        let mut message = vec![HANDSHAKE_CLIENT_HELLO];
        message.extend_from_slice(&[
            (body.len() >> 16) as u8,
            (body.len() >> 8) as u8,
            body.len() as u8,
        ]);
        message.extend_from_slice(&body);
        let mut record = vec![RECORD_HANDSHAKE, 0x03, 0x01];
        record.extend_from_slice(&(message.len() as u16).to_be_bytes());
        record.extend_from_slice(&message);
        record
    }

    #[test]
    fn empty_or_foreign_server_name_entries_present_no_name() {
        // server_name extension with an empty ServerNameList: no name at all.
        let hello = synthetic_hello(&[0x00, 0x00, 0x00, 0x02, 0x00, 0x00]);
        assert_eq!(client_hello_name(&hello).unwrap(), None);
        // A single entry of an unknown name type is skipped, not guessed at.
        let hello = synthetic_hello(&[
            0x00, 0x00, 0x00, 0x07, 0x00, 0x05, 0x01, 0x00, 0x02, b'x', b'y',
        ]);
        assert_eq!(client_hello_name(&hello).unwrap(), None);
        // A host_name entry with no bytes is malformed, not an empty name.
        let hello = synthetic_hello(&[0x00, 0x00, 0x00, 0x05, 0x00, 0x03, 0x00, 0x00, 0x00]);
        assert_eq!(
            client_hello_name(&hello),
            Err(SniError::Malformed("server name is empty"))
        );
    }

    #[test]
    fn tap_records_the_handshake_and_ignores_later_writes() {
        let flight = hex(OPENSSL_HELLO);
        let mut tap = RecordedHello::new(Vec::new());
        // Split awkwardly on purpose: a write boundary must not matter.
        tap.write_all(&flight[..7]).unwrap();
        assert_eq!(tap.name(), Err(SniError::Truncated));
        tap.write_all(&flight[7..]).unwrap();
        assert_eq!(tap.name().unwrap().as_deref(), Some("www.cloudflare.com"));
        assert_eq!(tap.recorded().len(), flight.len());
        tap.verify("www.cloudflare.com").unwrap();
        assert!(tap.verify("example.com").is_err());
        // Application data after the hello is not captured.
        tap.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(tap.recorded().len(), flight.len());
        let inner = tap.into_inner();
        assert_eq!(inner.len(), flight.len() + 18);
    }

    #[test]
    fn tap_keeps_a_short_write_short() {
        struct OneByte(Vec<u8>);
        impl Write for OneByte {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if buf.is_empty() {
                    return Ok(0);
                }
                self.0.push(buf[0]);
                Ok(1)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let flight = hex(OPENSSL_HELLO);
        let mut tap = RecordedHello::new(OneByte(Vec::new()));
        assert_eq!(tap.write(&flight).unwrap(), 1);
        // Only the byte the transport accepted is treated as sent.
        assert_eq!(tap.recorded().len(), 1);
    }

    #[test]
    fn hello_split_across_records_is_reassembled() {
        let flight = hex(OPENSSL_HELLO);
        // Re-frame the same 215-byte handshake message as two records.
        let message = &flight[5..];
        let (first, second) = message.split_at(100);
        let mut split = vec![RECORD_HANDSHAKE, 0x03, 0x01, 0x00, first.len() as u8];
        split.extend_from_slice(first);
        split.extend_from_slice(&[RECORD_HANDSHAKE, 0x03, 0x01, 0x00, second.len() as u8]);
        split.extend_from_slice(second);
        assert_eq!(
            client_hello_name(&split).unwrap().as_deref(),
            Some("www.cloudflare.com")
        );
    }
}
