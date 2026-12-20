//! The CA file libcurl uses when the guest app never sets `CURLOPT_CAINFO`.
//!
//! `CURLOPT_CAINFO` has a build-time default: the `--with-ca-bundle` path baked
//! into libcurl at configure time. The OpenSSL backend passes that exact path to
//! `SSL_CTX_load_verify_locations`, which reads it through `stat`/`fopen`, so a
//! guest can satisfy the default by serving the virtual CA bundle
//! (`wineglass-runtime` `net_extra::ca_bundle`) at whatever path the guest's
//! libcurl was built with. No guest cooperation is needed and no app behaviour
//! changes; only the bytes behind an already-required path are real.
//!
//! Measured on a real host with libcurl 8.24.0 (OpenSSL backend), no
//! `CURLOPT_CAINFO` call: verbose output reports
//! `CAfile: /etc/ssl/certs/ca-certificates.crt` and verification of
//! `https://example.com/` succeeds, while the same run with
//! `SSL_CERT_FILE=<unrelated CA>` still reports that compiled path and still
//! succeeds. The compiled default therefore wins over the OpenSSL environment,
//! which is why serving the *path* (not an env var) is the mechanism.
//!
//! Only `CAfile` defaults are covered. A libcurl built with `CApath` (a hashed
//! directory such as `/etc/ssl/certs`) looks for `<hash>.0` names that cannot be
//! synthesized from a single PEM; that case stays unsupported and is reported by
//! the caller as a miss rather than served with wrong bytes.

/// The guest-visible virtual CA bundle path, matching
/// `wineglass-runtime` `net_extra::ca_bundle::VIRTUAL_CA_PATH`.
pub const VIRTUAL_CA_PATH: &str = "/etc/ssl/cert.pem";

/// Log tag for the one line the caller prints when it serves the bundle, so a
/// device log documents which path the guest's libcurl asked for.
pub const LOG_TAG: &str = "wineglass:curl-cainfo";

/// CA file paths that released libcurl/OpenSSL builds are configured with as
/// the `CURLOPT_CAINFO` default. Each entry is a real upstream default:
/// curl's `--with-ca-bundle` examples and distro configure flags, plus OpenSSL's
/// `OPENSSLDIR/cert.pem` for builds where curl bakes no bundle path at all.
pub const LIBCURL_DEFAULT_CAFILES: &[&str] = &[
    // curl configure --with-ca-bundle default on Alpine/BSD and many iOS builds.
    "/etc/ssl/cert.pem",
    // Debian/Ubuntu libcurl4-openssl.
    "/etc/ssl/certs/ca-certificates.crt",
    // RHEL/Fedora libcurl.
    "/etc/pki/tls/certs/ca-bundle.crt",
    // Older SUSE and some static curl builds.
    "/etc/ssl/certs/ca-bundle.crt",
    // OpenSSL OPENSSLDIR default when curl bakes no bundle path.
    "/usr/local/ssl/cert.pem",
    // Homebrew OpenSSL 1.1/3 on macOS, a common iOS cross-build sysroot.
    "/usr/local/etc/openssl/cert.pem",
    "/usr/local/etc/openssl@3/cert.pem",
    "/opt/homebrew/etc/openssl@3/cert.pem",
];

/// Why a path should receive the virtual CA bundle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaRequest {
    /// The guest opened the canonical virtual bundle path directly.
    VirtualPath,
    /// The guest opened a path a libcurl build uses as its `CURLOPT_CAINFO`
    /// default, i.e. the app never called `CURLOPT_CAINFO`.
    LibcurlDefault(&'static str),
}

/// Classify a guest-requested path. `None` means "not ours": the caller must
/// fall through to its normal file handling, including a genuine `ENOENT`.
///
/// `/private` is stripped before matching because Darwin roots mount their real
/// filesystem there, so libcurl's baked `/etc/ssl/cert.pem` can legitimately
/// arrive as `/private/etc/ssl/cert.pem`. Trailing slashes are ignored for the
/// same reason a directory-open of the bundle path should not silently become a
/// file serve.
pub fn classify(path: &str) -> Option<CaRequest> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.strip_prefix("/private").unwrap_or(trimmed);
    if normalized == VIRTUAL_CA_PATH {
        return Some(CaRequest::VirtualPath);
    }
    LIBCURL_DEFAULT_CAFILES
        .iter()
        .find(|candidate| **candidate == normalized)
        .map(|candidate| CaRequest::LibcurlDefault(candidate))
}

/// True when the caller should serve the virtual bundle bytes instead of a
/// missing file. Kept separate from [`classify`] so callers can log the reason.
pub fn should_serve(path: &str) -> bool {
    classify(path).is_some()
}

/// The single log line a caller prints when it serves the bundle. A
/// `LibcurlDefault` reason proves the guest's libcurl fell back to its compiled
/// `CURLOPT_CAINFO` default, which is exactly what this module exists for.
pub fn served_log_line(path: &str) -> Option<String> {
    match classify(path)? {
        CaRequest::VirtualPath => Some(format!(
            "[{LOG_TAG}] served virtual CA bundle at {VIRTUAL_CA_PATH} (requested {path})"
        )),
        CaRequest::LibcurlDefault(default) => Some(format!(
            "[{LOG_TAG}] served virtual CA bundle at {VIRTUAL_CA_PATH} for libcurl CURLOPT_CAINFO default {default} (requested {path})"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_the_virtual_path_and_its_darwin_alias() {
        assert_eq!(classify(VIRTUAL_CA_PATH), Some(CaRequest::VirtualPath));
        assert_eq!(
            classify("/private/etc/ssl/cert.pem"),
            Some(CaRequest::VirtualPath)
        );
        assert_eq!(classify("/private/etc/ssl/cert.pem/"), classify(VIRTUAL_CA_PATH));
    }

    #[test]
    fn every_listed_default_is_served_as_a_libcurl_default() {
        for candidate in LIBCURL_DEFAULT_CAFILES {
            // /etc/ssl/cert.pem is both the virtual path and a libcurl default;
            // the virtual path classification wins and is equally correct.
            let expected = if *candidate == VIRTUAL_CA_PATH {
                Some(CaRequest::VirtualPath)
            } else {
                Some(CaRequest::LibcurlDefault(candidate))
            };
            assert_eq!(
                classify(candidate),
                expected,
                "{candidate} must be recognised as a CA bundle request"
            );
            assert!(candidate.starts_with('/'), "{candidate} must be absolute");
            assert!(
                candidate.ends_with(".pem") || candidate.ends_with(".crt"),
                "{candidate} must look like a PEM bundle file"
            );
            // Darwin resolves /etc through /private/etc; both spellings must work.
            let aliased = format!("/private{candidate}");
            assert_eq!(classify(&aliased), expected, "{aliased} must match");
        }
    }

    #[test]
    fn serves_the_measured_host_default() {
        // This is the exact CAfile libcurl 8.24/OpenSSL reported with no
        // CURLOPT_CAINFO on the host where the mechanism was measured.
        assert_eq!(
            classify("/etc/ssl/certs/ca-certificates.crt"),
            Some(CaRequest::LibcurlDefault("/etc/ssl/certs/ca-certificates.crt"))
        );
    }

    #[test]
    fn leaves_unrelated_and_app_owned_paths_alone() {
        for path in [
            "",
            "/",
            "/etc/ssl/private/key.pem",
            "/etc/ssl/certs",             // a CApath directory, not a CAfile
            "/etc/ssl/certs/abcd1234.0",  // hashed CApath entry
            "/var/mobile/Containers/App/cert.pem",
            "/etc/ssl/cert.pem.bak",
            "etc/ssl/cert.pem",           // relative, never a libcurl default
            "/etc/hosts",
        ] {
            assert_eq!(classify(path), None, "{path} must not be served");
            assert!(!should_serve(path));
            assert_eq!(served_log_line(path), None);
        }
    }

    #[test]
    fn log_line_names_both_the_served_and_requested_path() {
        let default = served_log_line("/etc/ssl/certs/ca-certificates.crt").unwrap();
        assert!(default.contains(LOG_TAG));
        assert!(default.contains(VIRTUAL_CA_PATH));
        assert!(default.contains("/etc/ssl/certs/ca-certificates.crt"));
        assert!(default.contains("CURLOPT_CAINFO"));

        let direct = served_log_line("/private/etc/ssl/cert.pem").unwrap();
        assert!(direct.contains("requested /private/etc/ssl/cert.pem"));
        assert!(!direct.contains("CURLOPT_CAINFO"));
    }
}
