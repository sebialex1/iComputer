//! Certificate validation failures surfaced as the `NSURLErrorDomain` -1200
//! series.
//!
//! A guest that reaches a server with a bad certificate must observe the same
//! distinction iOS makes, not one flat "secure connection failed". Apple's
//! documented mapping (Technical Note TN2232, Appendix A) is:
//!
//! | Code | Constant | Meaning |
//! |------|----------|---------|
//! | -1200 | `NSURLErrorSecureConnectionFailed` | secure connection failed, no more specific cause |
//! | -1201 | `NSURLErrorServerCertificateHasBadDate` | certificate expired or has an invalid date |
//! | -1202 | `NSURLErrorServerCertificateUntrusted` | certificate is not trusted |
//! | -1203 | `NSURLErrorServerCertificateHasUnknownRoot` | chain is not issued by a known root |
//! | -1204 | `NSURLErrorServerCertificateNotYetValid` | certificate is not yet valid |
//! | -1205 | `NSURLErrorClientCertificateRejected` | client certificate was rejected |
//! | -1206 | `NSURLErrorClientCertificateRequired` | server requires a client certificate |
//!
//! The host reaches this decision from two backends with different error prose:
//! the Android build hands the detail of a rustls/webpki verification failure
//! (`invalid peer certificate: …`) straight out of the TLS handshake, while the
//! desktop build shells out to the OS curl, whose OpenSSL text arrives as
//! `SSL certificate problem: …`. Both spellings are recognised here, so the
//! mapping does not depend on which transport produced the failure.
//!
//! Only text that names a certificate or a TLS handshake is classified. A
//! refused connection, a timeout or a DNS failure returns `None` so the caller
//! keeps its own transport code (-1004, -1001, -1003) instead of blaming a
//! certificate that was never seen.

/// `NSURLErrorSecureConnectionFailed`: the secure connection failed for a
/// reason that cannot be expressed more specifically.
pub const NSURL_ERROR_SECURE_CONNECTION_FAILED: i32 = -1200;
/// `NSURLErrorServerCertificateHasBadDate`: the server certificate has a date
/// that marks it expired (or otherwise invalid).
pub const NSURL_ERROR_SERVER_CERTIFICATE_HAS_BAD_DATE: i32 = -1201;
/// `NSURLErrorServerCertificateUntrusted`: the server certificate is not
/// trusted.
pub const NSURL_ERROR_SERVER_CERTIFICATE_UNTRUSTED: i32 = -1202;
/// `NSURLErrorServerCertificateHasUnknownRoot`: the certificate chain is not
/// issued by a known root certificate.
pub const NSURL_ERROR_SERVER_CERTIFICATE_HAS_UNKNOWN_ROOT: i32 = -1203;
/// `NSURLErrorServerCertificateNotYetValid`: the server certificate is not yet
/// inside its validity period.
pub const NSURL_ERROR_SERVER_CERTIFICATE_NOT_YET_VALID: i32 = -1204;
/// `NSURLErrorClientCertificateRejected`: the server rejected the client
/// certificate.
pub const NSURL_ERROR_CLIENT_CERTIFICATE_REJECTED: i32 = -1205;
/// `NSURLErrorClientCertificateRequired`: the server requires a client
/// certificate that the client does not have.
pub const NSURL_ERROR_CLIENT_CERTIFICATE_REQUIRED: i32 = -1206;

/// Classifies a certificate or TLS handshake failure detail into the matching
/// `NSURLErrorDomain` code.
///
/// Returns `None` when the detail is not a certificate validation failure, so
/// callers can fall through to their ordinary transport classification.
///
/// The order of the checks carries meaning: "not yet valid" must be tested
/// before "expired", because both are date failures and a not-yet-valid
/// certificate has a `notAfter` in the future rather than a past one. Within
/// the date group the specific codes -1201/-1204 win over the generic -1200.
pub fn classify(detail: &str) -> Option<i32> {
    let text = detail.to_ascii_lowercase();

    // Nothing here is about a certificate or a TLS handshake: leave the code to
    // the transport classifier.
    let mentions_tls = ["certificate", "tls", "ssl", "handshake"]
        .iter()
        .any(|needle| text.contains(needle));
    if !mentions_tls {
        return None;
    }

    // The OS curl path currently collapses every verification failure into one
    // phrase that carries no cause; classifying it would invent a detail that
    // was never observed, so the caller keeps its own generic code.
    if text.contains("transfer or certificate verification failed") {
        return None;
    }

    // A timeout, refusal or reset during a handshake says nothing about the
    // certificate: the caller keeps its transport code (-1001, -1004) for these
    // rather than reporting a certificate verdict it never reached.
    if [
        "timed out",
        "timeout",
        "deadline exceeded",
        "connection refused",
        "reset by peer",
        "broken pipe",
        "unreachable",
        "no route",
    ]
    .iter()
    .any(|needle| text.contains(needle))
    {
        return None;
    }

    // Date failures first, and "not yet valid" before "expired": both name a
    // date problem, but they are distinct NSURLError codes.
    // rustls spells it "NotValidYet" (and "certificate not valid yet: …" in its
    // richer variant); OpenSSL says "not yet valid".
    if text.contains("notvalidyet")
        || text.contains("not valid yet")
        || text.contains("not yet valid")
    {
        return Some(NSURL_ERROR_SERVER_CERTIFICATE_NOT_YET_VALID);
    }
    if text.contains("expired") || text.contains("bad date") || text.contains("baddatetime") {
        return Some(NSURL_ERROR_SERVER_CERTIFICATE_HAS_BAD_DATE);
    }

    // The server demanded mutual TLS and the client had nothing to present.
    if text.contains("client certificate required") || text.contains("certificate required") {
        return Some(NSURL_ERROR_CLIENT_CERTIFICATE_REQUIRED);
    }
    if text.contains("client certificate") && text.contains("reject") {
        return Some(NSURL_ERROR_CLIENT_CERTIFICATE_REJECTED);
    }

    // Chain building failed: rustls reports `UnknownIssuer` for a chain that
    // reaches no trusted root, and OpenSSL says the same in several ways. Both
    // are NSURLErrorServerCertificateHasUnknownRoot.
    if text.contains("unknownissuer")
        || text.contains("unknown issuer")
        || text.contains("unknown ca")
        || text.contains("unknown certificate authority")
        || text.contains("unable to get local issuer")
        || text.contains("unable to get issuer")
        || text.contains("unable to verify the first certificate")
        || text.contains("self-signed")
        || text.contains("self signed")
        || text.contains("unknown root")
    {
        return Some(NSURL_ERROR_SERVER_CERTIFICATE_HAS_UNKNOWN_ROOT);
    }

    // A certificate that is present but wrong: name mismatch, bad signature,
    // malformed encoding, revoked, or otherwise not trusted. Apple collapses
    // all of these into "the certificate for this server is invalid" (-1202).
    if text.contains("not valid for name")
        || text.contains("notvalidforname")
        || text.contains("hostname mismatch")
        || text.contains("no alternative certificate subject name")
        || text.contains("subject name")
        || text.contains("badsignature")
        || text.contains("bad signature")
        || text.contains("badencoding")
        || text.contains("bad encoding")
        || text.contains("unsupportedsignaturealgorithm")
        || text.contains("revoked")
        || text.contains("invalid peer certificate")
        || text.contains("certificate verify failed")
        || text.contains("invalid certificate")
        || text.contains("certificate is invalid")
    {
        return Some(NSURL_ERROR_SERVER_CERTIFICATE_UNTRUSTED);
    }

    // Everything else that is recognisably a certificate or handshake failure
    // keeps the generic secure-connection code: an alert, a protocol mismatch,
    // a server that presented no certificate at all.
    Some(NSURL_ERROR_SECURE_CONNECTION_FAILED)
}

/// Convenience wrapper for callers that have already decided the failure
/// belongs to TLS: falls back to `NSURLErrorSecureConnectionFailed` (-1200).
pub fn classify_or_secure_connection_failed(detail: &str) -> i32 {
    classify(detail).unwrap_or(NSURL_ERROR_SECURE_CONNECTION_FAILED)
}

/// The `localizedDescription`-style text iOS pairs with each code. Kept free of
/// host names, addresses and certificate subjects so a description can never
/// leak request detail into a guest-visible error or a log.
pub fn description(code: i32) -> Option<&'static str> {
    Some(match code {
        NSURL_ERROR_SECURE_CONNECTION_FAILED => {
            "A TLS error caused the secure connection to fail."
        }
        NSURL_ERROR_SERVER_CERTIFICATE_HAS_BAD_DATE => {
            "The certificate for this server has an invalid date, so the secure connection failed."
        }
        NSURL_ERROR_SERVER_CERTIFICATE_UNTRUSTED => {
            "The certificate for this server is invalid, so the secure connection failed."
        }
        NSURL_ERROR_SERVER_CERTIFICATE_HAS_UNKNOWN_ROOT => {
            "The certificate for this server was issued by an unknown authority, so the secure connection failed."
        }
        NSURL_ERROR_SERVER_CERTIFICATE_NOT_YET_VALID => {
            "The certificate for this server is not yet valid, so the secure connection failed."
        }
        NSURL_ERROR_CLIENT_CERTIFICATE_REJECTED => {
            "The server rejected the client certificate, so the secure connection failed."
        }
        NSURL_ERROR_CLIENT_CERTIFICATE_REQUIRED => {
            "The server requires a client certificate, so the secure connection failed."
        }
        _ => return None,
    })
}

/// True for the codes this module owns, so a caller can tell a certificate
/// verdict from an ordinary transport error.
pub fn is_certificate_code(code: i32) -> bool {
    (-1206..=-1200).contains(&code)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact prefix the Android TLS path puts in front of a rustls error
    /// (`https_tls::handshake`).
    fn rustls(detail: &str) -> String {
        format!("HTTPS TLS handshake failed: {detail}")
    }

    #[test]
    fn rustls_expired_certificate_is_bad_date() {
        assert_eq!(
            classify(&rustls("invalid peer certificate: Expired")),
            Some(NSURL_ERROR_SERVER_CERTIFICATE_HAS_BAD_DATE)
        );
        // rustls 0.23's richer variant, which carries the verification time.
        assert_eq!(
            classify(&rustls(
                "invalid peer certificate: certificate expired: verification time \
                 1760000000 (UNIX), but certificate is not valid after 1700000000 \
                 (60000000 seconds ago)"
            )),
            Some(NSURL_ERROR_SERVER_CERTIFICATE_HAS_BAD_DATE)
        );
    }

    #[test]
    fn rustls_not_yet_valid_is_its_own_code_not_expired() {
        assert_eq!(
            classify(&rustls("invalid peer certificate: NotValidYet")),
            Some(NSURL_ERROR_SERVER_CERTIFICATE_NOT_YET_VALID)
        );
        assert_eq!(
            classify(&rustls(
                "invalid peer certificate: certificate not valid yet: verification time \
                 1700000000 (UNIX), but certificate is not valid before 1800000000 \
                 (100000000 seconds in future)"
            )),
            Some(NSURL_ERROR_SERVER_CERTIFICATE_NOT_YET_VALID)
        );
    }

    #[test]
    fn rustls_unknown_issuer_is_unknown_root() {
        assert_eq!(
            classify(&rustls("invalid peer certificate: UnknownIssuer")),
            Some(NSURL_ERROR_SERVER_CERTIFICATE_HAS_UNKNOWN_ROOT)
        );
    }

    #[test]
    fn rustls_name_mismatch_and_bad_signature_are_untrusted() {
        let mismatch = rustls(
            "invalid peer certificate: certificate not valid for name \"example.com\"; \
             certificate is only valid for www.example.com",
        );
        assert_eq!(
            classify(&mismatch),
            Some(NSURL_ERROR_SERVER_CERTIFICATE_UNTRUSTED)
        );
        for detail in [
            "invalid peer certificate: BadSignature",
            "invalid peer certificate: BadEncoding",
            "invalid peer certificate: Revoked",
            "invalid peer certificate: UnsupportedSignatureAlgorithmContext { .. }",
        ] {
            assert_eq!(
                classify(&rustls(detail)),
                Some(NSURL_ERROR_SERVER_CERTIFICATE_UNTRUSTED),
                "detail: {detail}"
            );
        }
    }

    #[test]
    fn openssl_curl_text_from_the_os_curl_path_is_recognised() {
        // Captured from `curl https://expired.badssl.com/` on this machine.
        assert_eq!(
            classify("SSL certificate problem: certificate has expired"),
            Some(NSURL_ERROR_SERVER_CERTIFICATE_HAS_BAD_DATE)
        );
        assert_eq!(
            classify("SSL certificate problem: self-signed certificate"),
            Some(NSURL_ERROR_SERVER_CERTIFICATE_HAS_UNKNOWN_ROOT)
        );
        assert_eq!(
            classify("SSL certificate problem: unable to get local issuer certificate"),
            Some(NSURL_ERROR_SERVER_CERTIFICATE_HAS_UNKNOWN_ROOT)
        );
        assert_eq!(
            classify("SSL: no alternative certificate subject name matches target host name"),
            Some(NSURL_ERROR_SERVER_CERTIFICATE_UNTRUSTED)
        );
        assert_eq!(
            classify("SSL certificate problem: certificate is not yet valid"),
            Some(NSURL_ERROR_SERVER_CERTIFICATE_NOT_YET_VALID)
        );
    }

    #[test]
    fn non_certificate_failures_are_left_to_the_transport_classifier() {
        for detail in [
            "HTTPS connection failed: Connection refused (os error 111)",
            "HTTPS TLS handshake timed out",
            "HTTPS transfer timed out",
            "no bounded route to server",
            "connection reset by peer",
        ] {
            assert_eq!(classify(detail), None, "detail: {detail}");
        }
    }

    #[test]
    fn unrecognised_handshake_failure_stays_generic() {
        // A TLS alert or protocol failure is still a secure-connection failure,
        // just not a certificate verdict.
        assert_eq!(
            classify("HTTPS TLS handshake failed: received fatal alert: HandshakeFailure"),
            Some(NSURL_ERROR_SECURE_CONNECTION_FAILED)
        );
    }

    #[test]
    fn fallback_helper_never_returns_none() {
        assert_eq!(
            classify_or_secure_connection_failed("connection refused"),
            NSURL_ERROR_SECURE_CONNECTION_FAILED
        );
        assert_eq!(
            classify_or_secure_connection_failed("invalid peer certificate: Expired"),
            NSURL_ERROR_SERVER_CERTIFICATE_HAS_BAD_DATE
        );
    }

    #[test]
    fn codes_match_apples_documented_values() {
        // Technical Note TN2232, Appendix A.
        assert_eq!(NSURL_ERROR_SECURE_CONNECTION_FAILED, -1200);
        assert_eq!(NSURL_ERROR_SERVER_CERTIFICATE_HAS_BAD_DATE, -1201);
        assert_eq!(NSURL_ERROR_SERVER_CERTIFICATE_UNTRUSTED, -1202);
        assert_eq!(NSURL_ERROR_SERVER_CERTIFICATE_HAS_UNKNOWN_ROOT, -1203);
        assert_eq!(NSURL_ERROR_SERVER_CERTIFICATE_NOT_YET_VALID, -1204);
        assert_eq!(NSURL_ERROR_CLIENT_CERTIFICATE_REJECTED, -1205);
        assert_eq!(NSURL_ERROR_CLIENT_CERTIFICATE_REQUIRED, -1206);
        assert!(is_certificate_code(-1202));
        assert!(!is_certificate_code(-1004));
    }

    #[test]
    fn descriptions_exist_exactly_for_the_owned_codes() {
        for code in -1206..=-1200 {
            let text = description(code).unwrap_or_default();
            assert!(!text.is_empty(), "missing description for {code}");
            // No host, address or subject may reach a guest-visible message.
            assert!(!text.contains("http"), "leak in description for {code}");
        }
        assert_eq!(description(-1004), None);
        assert_eq!(description(-1207), None);
    }
}
