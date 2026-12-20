//! Exact mapping from host network failures to `NSURLErrorDomain` codes.
//!
//! A guest that talks to Foundation expects the numeric code Apple would have
//! produced, because apps branch on those numbers (`-1009` retry later,
//! `-1004` show "server unavailable", `-1200` TLS warning, ...). Deriving the
//! code from a formatted error string is lossy, so this module maps from the
//! structured data the host actually holds:
//!
//! - [`DarwinNetError`]: the normalised Darwin errno of a guest socket
//!   operation. This is the most precise input and is what socket call sites
//!   should use.
//! - [`std::io::Error`]: an underlying host I/O failure, mapped through
//!   [`std::io::ErrorKind`] so the result is identical on every host OS.
//! - [`DnsError`]: resolver outcomes, which keep "no such name" (`-1003`)
//!   distinct from "resolver failed" (`-1006`).
//! - [`NetworkError`]: the mediated HTTP/HTTPS transport error. Its `Io`
//!   variant has already been flattened to a string, so it falls back to a
//!   documented keyword match that can only ever be as precise as the text
//!   that survived; call sites that still hold the original `io::Error`
//!   should call [`from_io_error`] instead.
//!
//! Codes are the public `NSURLError*` constants; see [`NsUrlError::code`].

use std::io;

use super::bounded_dns::DnsError;
use super::{DarwinNetError, NetworkError};

/// The `NSError` domain these codes belong to.
pub const NSURL_ERROR_DOMAIN: &str = "NSURLErrorDomain";

/// The subset of `NSURLError` codes the host transport can produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NsUrlError {
    /// `NSURLErrorUnknown` (-1): a failure with no better classification,
    /// including states that indicate host-side misuse (double connect).
    Unknown,
    /// `NSURLErrorBadURL` (-1000): the URL is syntactically unusable.
    BadUrl,
    /// `NSURLErrorTimedOut` (-1001): the request or a socket wait expired.
    TimedOut,
    /// `NSURLErrorUnsupportedURL` (-1002): unusable scheme or URL syntax.
    UnsupportedUrl,
    /// `NSURLErrorCannotFindHost` (-1003): the name does not resolve.
    CannotFindHost,
    /// `NSURLErrorCannotConnectToHost` (-1004): the name resolved but no
    /// connection could be established to it.
    CannotConnectToHost,
    /// `NSURLErrorNetworkConnectionLost` (-1005): an established connection
    /// ended before the transfer finished.
    NetworkConnectionLost,
    /// `NSURLErrorDNSLookupFailed` (-1006): the lookup itself failed for a
    /// reason other than "this name does not exist".
    DnsLookupFailed,
    /// `NSURLErrorHTTPTooManyRedirects` (-1007).
    HttpTooManyRedirects,
    /// `NSURLErrorResourceUnavailable` (-1008): local resource exhaustion.
    ResourceUnavailable,
    /// `NSURLErrorNotConnectedToInternet` (-1009): no usable egress, or the
    /// launch policy refused this destination.
    NotConnectedToInternet,
    /// `NSURLErrorBadServerResponse` (-1011): the peer sent something that
    /// cannot be a valid response.
    BadServerResponse,
    /// `NSURLErrorCannotParseResponse` (-1017).
    CannotParseResponse,
    /// `NSURLErrorSecureConnectionFailed` (-1200): the TLS layer failed.
    SecureConnectionFailed,
    /// `NSURLErrorDataLengthExceedsMaximum` (-1103): the response exceeded the
    /// byte limit the host enforces.
    DataLengthExceedsMaximum,
}

impl NsUrlError {
    /// The numeric `NSURLError` code Foundation reports for this failure.
    pub fn code(self) -> i32 {
        match self {
            Self::Unknown => -1,
            Self::BadUrl => -1000,
            Self::TimedOut => -1001,
            Self::UnsupportedUrl => -1002,
            Self::CannotFindHost => -1003,
            Self::CannotConnectToHost => -1004,
            Self::NetworkConnectionLost => -1005,
            Self::DnsLookupFailed => -1006,
            Self::HttpTooManyRedirects => -1007,
            Self::ResourceUnavailable => -1008,
            Self::NotConnectedToInternet => -1009,
            Self::BadServerResponse => -1011,
            Self::CannotParseResponse => -1017,
            Self::SecureConnectionFailed => -1200,
            Self::DataLengthExceedsMaximum => -1103,
        }
    }

    /// The numeric code widened to the `i64` the Objective-C bridge carries.
    pub fn code_i64(self) -> i64 {
        i64::from(self.code())
    }

    /// `localizedDescription`-style text for the code. Never contains a URL,
    /// address, header or body, so it is safe to hand to a guest and to log.
    pub fn description(self) -> &'static str {
        match self {
            Self::Unknown => "unknown network error",
            Self::BadUrl => "bad URL",
            Self::TimedOut => "the request timed out",
            Self::UnsupportedUrl => "unsupported URL",
            Self::CannotFindHost => "a server with the specified hostname could not be found",
            Self::CannotConnectToHost => "could not connect to the server",
            Self::NetworkConnectionLost => "the network connection was lost",
            Self::DnsLookupFailed => "the DNS lookup failed",
            Self::HttpTooManyRedirects => "too many HTTP redirects",
            Self::ResourceUnavailable => "a required resource was unavailable",
            Self::NotConnectedToInternet => "the Internet connection appears to be offline",
            Self::BadServerResponse => "the server returned an invalid response",
            Self::CannotParseResponse => "the response could not be parsed",
            Self::SecureConnectionFailed => "a TLS error caused the secure connection to fail",
            Self::DataLengthExceedsMaximum => "the resource data exceeds the maximum allowed",
        }
    }
}

/// Precisely classify a normalised Darwin socket error.
///
/// The table follows Apple's `CFNetwork` behaviour for each errno:
/// connection-establishment failures collapse onto `-1004`, a connection that
/// existed and then broke onto `-1005`, absent connectivity onto `-1009`,
/// expired waits onto `-1001`, and local resource exhaustion onto `-1008`.
pub fn from_darwin_net_error(error: DarwinNetError) -> NsUrlError {
    use DarwinNetError as E;
    match error {
        // A wait expired (or would have blocked on a blocking socket).
        E::TimedOut | E::WouldBlock => NsUrlError::TimedOut,
        // No usable egress at all.
        E::NetworkDown => NsUrlError::NotConnectedToInternet,
        // Refused, unroutable, or otherwise not connectable.
        E::ConnectionRefused
        | E::HostUnreachable
        | E::NetworkUnreachable
        | E::AddressNotAvailable
        | E::AddressInUse
        | E::InvalidArgument
        | E::BadFd
        | E::NotSupported
        | E::FamilyNotSupported
        | E::InProgress
        | E::Already => NsUrlError::CannotConnectToHost,
        // Local fd or memory limits.
        E::TooManyFiles | E::NoBuffers => NsUrlError::ResourceUnavailable,
        // The policy layer refuses destinations; Foundation reports that as
        // "no Internet" so apps take their offline path.
        E::PermissionDenied => NsUrlError::NotConnectedToInternet,
        // A connection that existed and then failed mid-transfer.
        E::ConnectionReset
        | E::ConnectionAborted
        | E::BrokenPipe
        | E::NotConnected
        | E::Interrupted
        | E::Io => NsUrlError::NetworkConnectionLost,
        // EISCONN on a fresh dial is host-side misuse, not a network outcome.
        E::IsConnected => NsUrlError::Unknown,
    }
}

/// Precisely classify a host I/O failure.
///
/// [`io::ErrorKind`] is used rather than the raw errno so the mapping is the
/// same on every host OS the port targets (Linux, Android) instead of
/// inheriting that OS's errno numbering.
pub fn from_io_error(error: &io::Error) -> NsUrlError {
    use io::ErrorKind as K;
    match error.kind() {
        K::TimedOut | K::WouldBlock => NsUrlError::TimedOut,
        K::ConnectionRefused | K::HostUnreachable | K::NetworkUnreachable => {
            NsUrlError::CannotConnectToHost
        }
        K::AddrInUse | K::AddrNotAvailable | K::Unsupported => NsUrlError::CannotConnectToHost,
        K::NetworkDown => NsUrlError::NotConnectedToInternet,
        // The policy layer refuses destinations; see `from_darwin_net_error`.
        K::PermissionDenied => NsUrlError::NotConnectedToInternet,
        K::ConnectionReset
        | K::ConnectionAborted
        | K::BrokenPipe
        | K::NotConnected
        | K::Interrupted
        | K::UnexpectedEof => NsUrlError::NetworkConnectionLost,
        K::OutOfMemory => NsUrlError::ResourceUnavailable,
        K::NotFound => NsUrlError::CannotFindHost,
        K::InvalidInput => NsUrlError::CannotConnectToHost,
        // Malformed bytes from the peer, e.g. a truncated TLS record.
        K::InvalidData => NsUrlError::BadServerResponse,
        // `std` reports resolver failures this way, with no errno and no more
        // specific kind, so the message is the only evidence left. Measured:
        // a real `.invalid` lookup arrives as
        // `Uncategorized` / "failed to lookup address information: Name or
        // service not known", which must still classify as `-1003`.
        // Anything else is reported by `std` without an errno or a more
        // specific kind, and `ErrorKind` has no stable name for it, so the
        // message is the only evidence left. Measured on this host: a real
        // `.invalid` lookup arrives with no errno and the text "failed to
        // lookup address information: Name or service not known", which must
        // still classify as -1003 rather than unknown.
        _ => from_io_message(&error.to_string()).unwrap_or(NsUrlError::Unknown),
    }
}

/// Classify a resolver outcome.
///
/// "The name does not exist" and "the resolver could not answer" are different
/// failures with different retry behaviour, so they get different codes:
/// `Noname`/`NoData` are `-1003`, while a temporary or hard resolver failure
/// is `-1006`.
pub fn from_dns_error(error: DnsError) -> NsUrlError {
    match error {
        DnsError::InvalidName | DnsError::Noname | DnsError::NoData => NsUrlError::CannotFindHost,
        DnsError::Temporary | DnsError::Failed => NsUrlError::DnsLookupFailed,
        // The launcher policy declined the name.
        DnsError::Denied => NsUrlError::NotConnectedToInternet,
    }
}

/// Classify a mediated HTTP/HTTPS transport error.
///
/// For `NetworkError::Io` the original `io::Error` is already gone, so the
/// message text is the only evidence left. The keyword sets are fixed and
/// ordered, and everything unmatched falls back to `-1004`; a call site that
/// still holds the original error should use [`from_io_error`] instead, which
/// is exact.
pub fn from_network_error(error: &NetworkError) -> NsUrlError {
    match error {
        // Apple separates "the URL cannot be parsed" (`-1000`) from "the
        // scheme is not supported" (`-1002`); the variant carries both.
        NetworkError::InvalidUrl(message) => {
            if message.to_ascii_lowercase().contains("unsupported scheme") {
                NsUrlError::UnsupportedUrl
            } else {
                NsUrlError::BadUrl
            }
        }
        NetworkError::BlockedByPolicy(_) => NsUrlError::NotConnectedToInternet,
        NetworkError::TooManyRedirects => NsUrlError::HttpTooManyRedirects,
        NetworkError::TlsUnavailable(_) => NsUrlError::SecureConnectionFailed,
        NetworkError::Io(message) => {
            from_io_message(message).unwrap_or(NsUrlError::CannotConnectToHost)
        }
    }
}

/// The numeric code Foundation should carry for a transport error.
pub fn code_for_network_error(error: &NetworkError) -> i64 {
    from_network_error(error).code_i64()
}

/// Recognise a flattened error message, or `None` when it carries no usable
/// evidence. Callers choose the default: `-1004` for a transport `Io` failure
/// (matching the previous Foundation classification) and `-1` for an
/// otherwise unclassified host `io::Error`.
fn from_io_message(message: &str) -> Option<NsUrlError> {
    let m = message.to_ascii_lowercase();
    let has = |keys: &[&str]| keys.iter().any(|k| m.contains(k));

    if has(&[
        "deadline exceeded",
        "timed out",
        "timeout",
        "temporarily unavailable",
    ]) {
        Some(NsUrlError::TimedOut)
    } else if has(&[
        "resolution failed",
        "could not resolve",
        "lookup",
        "name or service",
        "no such host",
        "name not known",
    ]) {
        Some(NsUrlError::CannotFindHost)
    } else if has(&[
        "connection reset",
        "broken pipe",
        "connection aborted",
        "connection closed",
        "unexpected eof",
        "not connected",
    ]) {
        Some(NsUrlError::NetworkConnectionLost)
    } else if has(&[
        // The interface is down, or the launch policy refused the route:
        // Foundation reports both as "no Internet".
        "network is down",
        "no bounded route",
    ]) {
        Some(NsUrlError::NotConnectedToInternet)
    } else if has(&["tls handshake", "ssl", "certificate"])
        && !m.contains("transfer or certificate verification failed")
    {
        Some(NsUrlError::SecureConnectionFailed)
    } else if has(&[
        // The peer answer could not be parsed at all; Apple's code for that is
        // -1017, distinct from "the server sent bad data" (-1011).
        "malformed http response",
        "invalid https response",
        "too many informational https responses",
    ]) {
        Some(NsUrlError::CannotParseResponse)
    } else if has(&["response exceeded byte limit", "data length exceeds"]) {
        Some(NsUrlError::DataLengthExceedsMaximum)
    } else if has(&["network is unreachable", "no route"]) {
        // The name resolved but nothing can be dialled: -1004, not -1009.
        Some(NsUrlError::CannotConnectToHost)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(error: DarwinNetError) -> i32 {
        from_darwin_net_error(error).code()
    }

    #[test]
    fn darwin_errno_mapping_is_exact() {
        // A wait expired.
        assert_eq!(code(DarwinNetError::TimedOut), -1001);
        assert_eq!(code(DarwinNetError::WouldBlock), -1001);
        // No egress.
        assert_eq!(code(DarwinNetError::NetworkDown), -1009);
        assert_eq!(code(DarwinNetError::PermissionDenied), -1009);
        // Could not establish a connection.
        for e in [
            DarwinNetError::ConnectionRefused,
            DarwinNetError::HostUnreachable,
            DarwinNetError::NetworkUnreachable,
            DarwinNetError::AddressNotAvailable,
            DarwinNetError::AddressInUse,
            DarwinNetError::InvalidArgument,
            DarwinNetError::BadFd,
            DarwinNetError::NotSupported,
            DarwinNetError::FamilyNotSupported,
            DarwinNetError::InProgress,
            DarwinNetError::Already,
        ] {
            assert_eq!(code(e), -1004, "{e:?} must be CannotConnectToHost");
        }
        // A live connection that broke.
        for e in [
            DarwinNetError::ConnectionReset,
            DarwinNetError::ConnectionAborted,
            DarwinNetError::BrokenPipe,
            DarwinNetError::NotConnected,
            DarwinNetError::Interrupted,
            DarwinNetError::Io,
        ] {
            assert_eq!(code(e), -1005, "{e:?} must be NetworkConnectionLost");
        }
        // Local limits.
        assert_eq!(code(DarwinNetError::TooManyFiles), -1008);
        assert_eq!(code(DarwinNetError::NoBuffers), -1008);
        // Host-side misuse has no network classification.
        assert_eq!(code(DarwinNetError::IsConnected), -1);
    }

    #[test]
    fn dns_distinguishes_missing_name_from_resolver_failure() {
        assert_eq!(from_dns_error(DnsError::Noname).code(), -1003);
        assert_eq!(from_dns_error(DnsError::NoData).code(), -1003);
        assert_eq!(from_dns_error(DnsError::InvalidName).code(), -1003);
        assert_eq!(from_dns_error(DnsError::Temporary).code(), -1006);
        assert_eq!(from_dns_error(DnsError::Failed).code(), -1006);
        assert_eq!(from_dns_error(DnsError::Denied).code(), -1009);
    }

    #[test]
    fn io_kinds_map_without_os_specific_errno() {
        use io::ErrorKind as K;
        let cases = [
            (K::TimedOut, -1001),
            (K::WouldBlock, -1001),
            (K::ConnectionRefused, -1004),
            (K::HostUnreachable, -1004),
            (K::NetworkUnreachable, -1004),
            (K::NetworkDown, -1009),
            (K::PermissionDenied, -1009),
            (K::ConnectionReset, -1005),
            (K::ConnectionAborted, -1005),
            (K::BrokenPipe, -1005),
            (K::UnexpectedEof, -1005),
            (K::OutOfMemory, -1008),
            (K::NotFound, -1003),
            (K::InvalidData, -1011),
            (K::Other, -1),
        ];
        for (kind, expected) in cases {
            let error = io::Error::from(kind);
            assert_eq!(
                from_io_error(&error).code(),
                expected,
                "{kind:?} must map to {expected}"
            );
        }
    }

    #[test]
    fn unstructured_host_errors_still_classify_from_their_message() {
        use io::ErrorKind as K;
        // Measured on this host: an unresolvable name surfaces as
        // `Uncategorized` with the resolver text and no errno. It must still
        // be -1003, not "unknown".
        let dns = io::Error::new(
            K::Other,
            "failed to lookup address information: Name or service not known",
        );
        assert_eq!(from_io_error(&dns).code(), -1003);
        // Evidence-free text stays honestly unclassified.
        let novel = io::Error::new(K::Other, "a failure nobody documented");
        assert_eq!(from_io_error(&novel).code(), -1);
    }

    #[test]
    fn transport_error_variants_keep_their_exact_codes() {
        let cases = [
            (
                NetworkError::InvalidUrl("unsupported scheme \"ftp\"".into()),
                -1002,
            ),
            (NetworkError::InvalidUrl("missing scheme".into()), -1000),
            (
                NetworkError::BlockedByPolicy("localhost blocked".into()),
                -1009,
            ),
            (NetworkError::TooManyRedirects, -1007),
            (
                NetworkError::TlsUnavailable("no trust anchors".into()),
                -1200,
            ),
            (
                NetworkError::Io("HTTPS request deadline exceeded".into()),
                -1001,
            ),
            (NetworkError::Io("connection reset by peer".into()), -1005),
            (NetworkError::Io("no bounded route to host".into()), -1009),
            (NetworkError::Io("network is unreachable".into()), -1004),
            (NetworkError::Io("network is down".into()), -1009),
            (NetworkError::Io("tls handshake failure".into()), -1200),
            (
                NetworkError::Io("invalid HTTPS response status line".into()),
                -1017,
            ),
            (
                NetworkError::Io("HTTPS response exceeded byte limit".into()),
                -1103,
            ),
            (NetworkError::Io("unrecognised failure".into()), -1004),
        ];
        for (error, expected) in cases {
            assert_eq!(
                code_for_network_error(&error),
                expected,
                "{error:?} must map to {expected}"
            );
        }
    }

    #[test]
    fn codes_match_apples_public_constants() {
        // Spot-check the numbers against the documented NSURLError values so a
        // typo in `code()` cannot pass by agreeing with itself.
        let expected = [
            (NsUrlError::Unknown, -1),
            (NsUrlError::BadUrl, -1000),
            (NsUrlError::TimedOut, -1001),
            (NsUrlError::UnsupportedUrl, -1002),
            (NsUrlError::CannotFindHost, -1003),
            (NsUrlError::CannotConnectToHost, -1004),
            (NsUrlError::NetworkConnectionLost, -1005),
            (NsUrlError::DnsLookupFailed, -1006),
            (NsUrlError::HttpTooManyRedirects, -1007),
            (NsUrlError::ResourceUnavailable, -1008),
            (NsUrlError::NotConnectedToInternet, -1009),
            (NsUrlError::BadServerResponse, -1011),
            (NsUrlError::CannotParseResponse, -1017),
            (NsUrlError::SecureConnectionFailed, -1200),
            (NsUrlError::DataLengthExceedsMaximum, -1103),
        ];
        for (error, code) in expected {
            assert_eq!(error.code(), code);
            assert_eq!(error.code_i64(), i64::from(code));
            assert!(!error.description().is_empty());
        }
        assert_eq!(NSURL_ERROR_DOMAIN, "NSURLErrorDomain");
    }
}
