//! ALPN (RFC 7301) protocol selection for the host TLS transport.
//!
//! The guest's HTTPS hop speaks HTTP/1.1. The transport offers `http/1.1` in
//! its ClientHello, but until now nothing read back what the server selected:
//! the negotiated protocol was assumed rather than observed, so a server that
//! answered with something else was only noticed later, as an unparseable
//! response. This module returns the real result of the handshake so the hop
//! can log it and refuse a protocol this client cannot speak.
//!
//! There is no network, clock or global state here: the caller hands over
//! exactly what the TLS stack reported, and gets back the classification. That
//! keeps the decision testable without a socket, and keeps the one place that
//! touches the handshake in the transport.

/// The only application protocol this client offers and can speak. The HTTPS
/// transport frames requests as HTTP/1.1, so negotiating anything else would
/// produce bytes it cannot encode or parse.
pub const HTTP_1_1: &[u8] = b"http/1.1";

/// Longest protocol name rendered into a log line. RFC 7301 leaves identifier
/// length to each protocol; every registered name is far shorter than this, so
/// a longer one is a server behaving badly and is not worth logging in full.
const MAX_LOGGED_NAME: usize = 32;

/// What the server's ALPN selection means for this client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// The server selected the protocol the client offered.
    Http11,
    /// The server returned no selection at all. RFC 7301 makes the extension
    /// optional for the server; a client that offered only HTTP/1.1 continues
    /// in HTTP/1.1, which is what every server that ignores ALPN expects.
    None,
    /// The server selected a protocol this client never offered, or one it
    /// cannot speak. The handshake may well have succeeded, but no HTTP/1.1
    /// request can follow.
    Unsupported,
}

/// The real result of ALPN negotiation, as observed after the handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    protocol: Option<Vec<u8>>,
    kind: Protocol,
}

impl Selection {
    /// The exact bytes the server selected, unchanged. `None` means the server
    /// sent no selection.
    pub fn protocol(&self) -> Option<&[u8]> {
        self.protocol.as_deref()
    }

    pub fn kind(&self) -> Protocol {
        self.kind
    }

    /// Whether an HTTP/1.1 request can be sent on this connection.
    pub fn is_usable(&self) -> bool {
        self.kind != Protocol::Unsupported
    }

    /// Log-safe rendering of the selection. A server chooses these bytes, so
    /// they are bounded and stripped of control characters before they can
    /// reach a device log line.
    pub fn label(&self) -> String {
        match self.kind {
            Protocol::Http11 => String::from_utf8_lossy(HTTP_1_1).into_owned(),
            Protocol::None => "none".to_owned(),
            Protocol::Unsupported => {
                let raw = self.protocol.as_deref().unwrap_or(&[]);
                let mut out = String::with_capacity(raw.len().min(MAX_LOGGED_NAME) + 1);
                for &byte in raw.iter().take(MAX_LOGGED_NAME) {
                    // Only graphic ASCII survives verbatim: no newline, no
                    // escape sequence, nothing that could forge a log field.
                    out.push(if byte.is_ascii_graphic() {
                        byte as char
                    } else {
                        '?'
                    });
                }
                if raw.len() > MAX_LOGGED_NAME {
                    out.push('+');
                }
                out
            }
        }
    }
}

/// The ALPN protocol list this client sends in its ClientHello. One entry: the
/// only protocol the transport can frame.
pub fn offer() -> Vec<Vec<u8>> {
    vec![HTTP_1_1.to_vec()]
}

/// Classify what the TLS stack reported for the completed handshake.
///
/// `selected` is exactly `ClientConnection::alpn_protocol()`: `None` when the
/// server sent no ALPN extension, otherwise the single protocol it chose.
/// Protocol identifiers are compared as whole byte strings, case-sensitively,
/// because RFC 7301 defines them as opaque octets.
pub fn classify(selected: Option<&[u8]>) -> Selection {
    let kind = match selected {
        Some(bytes) if bytes == HTTP_1_1 => Protocol::Http11,
        // An empty selection is not HTTP/1.1 and not an absence: a server that
        // sends an empty protocol is malformed, and treating it as silence
        // would hide that.
        Some(_) => Protocol::Unsupported,
        None => Protocol::None,
    };
    Selection {
        protocol: selected.map(<[u8]>::to_vec),
        kind,
    }
}

/// Classify the selection and fail the hop when it cannot carry HTTP/1.1.
///
/// A transport that only logs a mismatch would still send a request the peer
/// cannot read, so the unusable case is an error the caller can report as a
/// TLS failure with the measured reason attached.
pub fn enforce(selected: Option<&[u8]>) -> Result<Selection, AlpnError> {
    let selection = classify(selected);
    if selection.is_usable() {
        Ok(selection)
    } else {
        Err(AlpnError {
            label: selection.label(),
        })
    }
}

/// The server selected a protocol this client cannot speak.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlpnError {
    label: String,
}

impl AlpnError {
    /// The bounded, log-safe name of the protocol that was selected.
    pub fn label(&self) -> &str {
        &self.label
    }
}

impl std::fmt::Display for AlpnError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "HTTPS server selected ALPN protocol \"{}\", which this client cannot speak",
            self.label
        )
    }
}

impl std::error::Error for AlpnError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offer_contains_only_http_1_1() {
        assert_eq!(offer(), vec![b"http/1.1".to_vec()]);
    }

    #[test]
    fn server_selecting_http_1_1_is_the_offered_protocol() {
        let selection = classify(Some(b"http/1.1"));
        assert_eq!(selection.kind(), Protocol::Http11);
        assert!(selection.is_usable());
        assert_eq!(selection.protocol(), Some(&b"http/1.1"[..]));
        assert_eq!(selection.label(), "http/1.1");
    }

    #[test]
    fn no_selection_stays_usable_as_http_1_1() {
        let selection = classify(None);
        assert_eq!(selection.kind(), Protocol::None);
        assert!(selection.is_usable());
        assert_eq!(selection.protocol(), None);
        // Distinct from a real selection, so a log never claims the server
        // agreed when it said nothing.
        assert_eq!(selection.label(), "none");
    }

    #[test]
    fn server_selecting_h2_is_rejected() {
        let selection = classify(Some(b"h2"));
        assert_eq!(selection.kind(), Protocol::Unsupported);
        assert!(!selection.is_usable());
        let error = enforce(Some(b"h2")).expect_err("h2 is not speakable");
        assert_eq!(error.label(), "h2");
        assert!(error.to_string().contains("\"h2\""));
    }

    #[test]
    fn protocol_names_are_compared_as_exact_octets() {
        // Same letters, different case and a trailing space are different
        // identifiers under RFC 7301, not near-matches.
        for other in [&b"HTTP/1.1"[..], &b"http/1.1 "[..], &b"http/1.10"[..]] {
            let selection = classify(Some(other));
            assert_eq!(
                selection.kind(),
                Protocol::Unsupported,
                "{:?} must not match http/1.1",
                other
            );
        }
    }

    #[test]
    fn empty_selection_is_malformed_not_silence() {
        let selection = classify(Some(b""));
        assert_eq!(selection.kind(), Protocol::Unsupported);
        assert!(enforce(Some(b"")).is_err());
    }

    #[test]
    fn label_is_bounded_and_printable() {
        let mut hostile = vec![b'\n'; 200];
        hostile.extend_from_slice(b"x");
        let selection = classify(Some(&hostile));
        let label = selection.label();
        assert!(label.len() <= MAX_LOGGED_NAME + 1, "label: {:?}", label);
        assert!(
            label.chars().all(|c| c.is_ascii_graphic()),
            "label: {:?}",
            label
        );
        assert!(label.ends_with('+'), "truncation is marked: {:?}", label);
        // The real bytes are still returned intact for a caller that needs
        // them; only the log rendering is lossy.
        assert_eq!(selection.protocol().map(<[u8]>::len), Some(201));
    }

    #[test]
    fn enforce_passes_through_a_usable_selection() {
        let selection = enforce(Some(b"http/1.1")).expect("http/1.1 is usable");
        assert_eq!(selection.kind(), Protocol::Http11);
        assert_eq!(
            enforce(None).expect("silence is usable").kind(),
            Protocol::None
        );
    }
}
