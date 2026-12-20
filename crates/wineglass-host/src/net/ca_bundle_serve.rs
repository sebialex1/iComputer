//! The virtual CA bundle a guest sees at `/etc/ssl/cert.pem`.
//!
//! A ported app that verifies TLS itself (OpenSSL, BoringSSL, a bundled curl)
//! opens `/etc/ssl/cert.pem` and expects a Mozilla-style concatenated PEM trust
//! store. On iOS that path exists; here it does not, so the guest stub layer
//! publishes a virtual file (see `wineglass-runtime`'s
//! `stubs/guest_tcp_ca_bundle.rs`, which owns the `stat` shim and the
//! `set_bundle` hand-off). This module is the host half: it produces the bytes
//! that get served, from trust roots that actually exist at runtime.
//!
//! ## Why the bundle is not built from `webpki-roots`
//!
//! The host's Android TLS transport validates with `webpki_roots::TLS_SERVER_ROOTS`,
//! and reading those anchors directly would guarantee that the guest trusts
//! exactly what the host transport trusts. That is not possible: those roots are
//! `rustls_pki_types::TrustAnchor` values carrying only `subject`,
//! `subject_public_key_info` and `name_constraints` — no full X.509 DER — and the
//! compiled-in PEM appears only inside comments in webpki-roots' generated
//! source, so it cannot be recovered at runtime. Re-encoding subject + SPKI is
//! not a certificate. Measured, not assumed: see the T001 agent log.
//!
//! What *does* exist is the platform's own PEM store, which is what everything
//! else on the device trusts:
//! - Android: `/apex/com.android.conscrypt/cacerts` (Android 14+) and
//!   `/system/etc/security/cacerts`, one PEM file per root, world-readable.
//! - Unix desktops used for development: the usual openssl bundle files.
//!
//! ## Selection policy
//!
//! A bundle file is complete by construction, so the first file source that
//! yields at least one certificate wins outright and the rest are not read.
//! Directories are merged only when no file source produced anything: a single
//! Android directory can be partial (the APEX module and the system partition
//! both ship roots), so all of them are combined. Certificates are keyed by
//! their DER bytes, so duplicates across sources collapse and the output is
//! byte-identical regardless of directory order or file name ordering. That
//! determinism is what makes the bundle size in a log line comparable between
//! runs.
//!
//! Nothing here dials, resolves or trusts anything on its own: it only turns
//! local PEM files into the bytes the guest asked for, and every certificate it
//! emits is structurally checked (base64 decodes, DER is a SEQUENCE whose
//! declared length matches the decoded length) so a text dump, a CSR or a key
//! in the same directory cannot leak into the trust store.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, OnceLock};

/// The path the guest looks for a CA bundle at, and the only path this module
/// answers for.
pub const VIRTUAL_PATH: &str = "/etc/ssl/cert.pem";

/// Paths the guest stub layer treats as the same virtual file. Kept in step
/// with `wineglass-runtime`'s `stubs/guest_tcp_ca_bundle.rs`.
pub const ALIAS_PATHS: [&str; 2] = ["/etc/ssl/certs/ca-certificates.crt", "/etc/ssl/cert.pem"];

/// A single source is not allowed to blow up the bundle. Real bundles are a few
/// hundred kilobytes; this only rejects something pathological (a device dump or
/// a binary misnamed `.pem`) before it is read into memory.
const MAX_SOURCE_BYTES: u64 = 8 << 20;

/// Smallest plausible DER certificate. A root certificate is far larger; this
/// keeps a truncated or obviously fake block out of the trust store.
const MIN_CERT_DER_BYTES: usize = 100;

const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const END: &str = "-----END CERTIFICATE-----";

/// How a source is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// One concatenated PEM file.
    File,
    /// A directory of one-certificate-per-file PEM files.
    Dir,
}

/// A candidate trust store, in priority order. Deliberately a fixed table
/// rather than anything derived from the app being run: the trust roots a guest
/// sees must not depend on which bundle was imported.
const SOURCES: &[(&str, SourceKind)] = &[
    // Android: the platform store.
    ("/apex/com.android.conscrypt/cacerts", SourceKind::Dir),
    ("/system/etc/security/cacerts", SourceKind::Dir),
    // Unix bundle files, most complete first.
    ("/etc/ssl/certs/ca-certificates.crt", SourceKind::File),
    ("/etc/pki/tls/certs/ca-bundle.crt", SourceKind::File),
    ("/etc/ssl/ca-bundle.pem", SourceKind::File),
    ("/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem", SourceKind::File),
    // Last: some systems ship only this one, and on others it is a symlink to
    // one of the files above (deduplication makes that harmless).
    ("/etc/ssl/cert.pem", SourceKind::File),
];

/// The candidate sources in priority order, for logging and diagnosis.
pub fn sources() -> &'static [(&'static str, SourceKind)] {
    SOURCES
}

/// Whether `path` is the virtual CA bundle the guest may open.
pub fn is_virtual_path(path: &str) -> bool {
    ALIAS_PATHS.contains(&path)
}

/// A trust store ready to be served, with the numbers needed to log it.
#[derive(Debug, Clone)]
pub struct CaBundle {
    bytes: Vec<u8>,
    certs: usize,
    sources: Vec<&'static str>,
}

impl CaBundle {
    /// The PEM bytes to serve at [`VIRTUAL_PATH`].
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Number of distinct certificates in the bundle.
    pub fn certs(&self) -> usize {
        self.certs
    }

    /// Sources that contributed, in priority order.
    pub fn sources(&self) -> &[&'static str] {
        &self.sources
    }

    /// Byte length, which is the `st_size` the guest's `stat` must report.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// Build the bundle from the first source that can supply it. `None` means no
/// candidate path held a single usable certificate, which is the one case where
/// the guest must keep seeing `ENOENT`.
pub fn build() -> Option<CaBundle> {
    // A complete bundle file wins outright; directories are the fallback.
    for &(path, kind) in SOURCES {
        if kind == SourceKind::File {
            if let Some(certs) = read_file_certs(Path::new(path)) {
                if !certs.is_empty() {
                    return Some(finish(certs, vec![path]));
                }
            }
        }
    }

    let mut merged: BTreeSet<Vec<u8>> = BTreeSet::new();
    let mut used = Vec::new();
    for &(path, kind) in SOURCES {
        if kind != SourceKind::Dir {
            continue;
        }
        let certs = read_dir_certs(Path::new(path));
        if !certs.is_empty() {
            used.push(path);
            merged.extend(certs);
        }
    }
    if merged.is_empty() {
        return None;
    }
    Some(finish(merged, used))
}

fn finish(certs: BTreeSet<Vec<u8>>, sources: Vec<&'static str>) -> CaBundle {
    let mut bytes = Vec::with_capacity(certs.len() * 1500);
    for der in &certs {
        bytes.extend_from_slice(BEGIN.as_bytes());
        bytes.push(b'\n');
        for line in base64_encode(der).as_bytes().chunks(64) {
            bytes.extend_from_slice(line);
            bytes.push(b'\n');
        }
        bytes.extend_from_slice(END.as_bytes());
        bytes.push(b'\n');
    }
    CaBundle {
        bytes,
        certs: certs.len(),
        sources,
    }
}

/// The bundle, built once per process. Cached even when empty-`None`: a device
/// with no readable trust store should not re-scan the filesystem per request.
pub fn load() -> Option<&'static Arc<CaBundle>> {
    static CACHE: OnceLock<Option<Arc<CaBundle>>> = OnceLock::new();
    CACHE.get_or_init(|| build().map(Arc::new)).as_ref()
}

/// The bytes to serve for a guest path, or `None` when the guest must see
/// `ENOENT` (not a virtual path, or no trust roots could be found).
pub fn serve(path: &str) -> Option<Arc<CaBundle>> {
    if !is_virtual_path(path) {
        return None;
    }
    load().cloned()
}

/// Build the bundle and log one measured line. Idempotent; returns whether a
/// bundle is available. Call once at launch, before the guest runs.
pub fn install() -> bool {
    static LOGGED: OnceLock<bool> = OnceLock::new();
    *LOGGED.get_or_init(|| match load() {
        Some(bundle) => {
            eprintln!(
                "[wineglass:ca-bundle] path={VIRTUAL_PATH} status=ready certs={} bytes={} sources={}",
                bundle.certs(),
                bundle.len(),
                bundle.sources().join(",")
            );
            true
        }
        None => {
            eprintln!(
                "[wineglass:ca-bundle] path={VIRTUAL_PATH} status=unavailable certs=0 bytes=0 reason=no-local-trust-roots"
            );
            false
        }
    })
}

fn read_file_certs(path: &Path) -> Option<BTreeSet<Vec<u8>>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_SOURCE_BYTES {
        return None;
    }
    let raw = std::fs::read(path).ok()?;
    Some(certificates_in(&raw).into_iter().collect())
}

fn read_dir_certs(dir: &Path) -> BTreeSet<Vec<u8>> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return BTreeSet::new();
    };
    let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    // Directory order is filesystem order; sort so a partial read is at least
    // reproducible.
    paths.sort();
    let mut out = BTreeSet::new();
    for path in paths {
        if let Some(certs) = read_file_certs(&path) {
            out.extend(certs);
        }
    }
    out
}

/// Every well-formed certificate in `input`, as canonical DER. Text outside the
/// PEM markers (openssl `-text` dumps sit above the blocks in Android's store)
/// is ignored, as are blocks that do not decode to a plausible certificate.
pub fn certificates_in(input: &[u8]) -> Vec<Vec<u8>> {
    let text = String::from_utf8_lossy(input);
    let mut out = Vec::new();
    let mut rest = text.as_ref();
    while let Some(start) = rest.find(BEGIN) {
        let after = &rest[start + BEGIN.len()..];
        let Some(end) = after.find(END) else { break };
        if let Some(der) = decode_certificate(&after[..end]) {
            out.push(der);
        }
        rest = &after[end + END.len()..];
    }
    out
}

/// Base64 body -> DER, accepted only if it is a DER SEQUENCE of a size that can
/// be a certificate and the declared length matches the decoded length.
fn decode_certificate(body: &str) -> Option<Vec<u8>> {
    let der = base64_decode(body)?;
    if der.len() < MIN_CERT_DER_BYTES || der.first() != Some(&0x30) {
        return None;
    }
    let declared = der_sequence_len(&der)?;
    (declared == der.len()).then_some(der)
}

/// Total encoded length of a DER SEQUENCE, header included.
fn der_sequence_len(der: &[u8]) -> Option<usize> {
    let (first, rest) = der.split_first()?;
    if *first != 0x30 {
        return None;
    }
    let (&len_first, rest) = rest.split_first()?;
    if len_first & 0x80 == 0 {
        return Some(2 + len_first as usize);
    }
    let count = (len_first & 0x7f) as usize;
    // Four length bytes is already far more than any certificate needs.
    if count == 0 || count > 4 || rest.len() < count {
        return None;
    }
    let mut len = 0usize;
    for &b in &rest[..count] {
        len = (len << 8) | b as usize;
    }
    Some(2 + count + len)
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    let mut padding = false;
    for byte in input.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                padding = true;
                continue;
            }
            b' ' | b'\t' | b'\r' | b'\n' => continue,
            _ => return None,
        };
        // Data after padding means the block is corrupt, not merely wrapped.
        if padding {
            return None;
        }
        acc = (acc << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(n >> 12) as usize & 0x3f] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A structurally valid certificate body: DER SEQUENCE of 260 bytes. Not a
    /// real certificate, but it exercises the same code path as one.
    const DER_260: &str = "\
MIIBAAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4fICEiIyQlJicoKSor
LC0uLzAxMjM0NTY3ODk6Ozw9Pj9AQUJDREVGR0hJSktMTU5PUFFSU1RVVldYWVpb
XF1eX2BhYmNkZWZnaGlqa2xtbm9wcXJzdHV2d3h5ent8fX5/gIGCg4SFhoeIiYqL
jI2Oj5CRkpOUlZaXmJmam5ydnp+goaKjpKWmp6ipqqusra6vsLGys7S1tre4ubq7
vL2+v8DBwsPExcbHyMnKy8zNzs/Q0dLT1NXW19jZ2tvc3d7f4OHi4+Tl5ufo6err
7O3u7/Dx8vP09fb3+Pn6+/z9/v8=";

    /// A second distinct certificate body of the same shape.
    const DER_260_B: &str = "\
MIIBAKurq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6ur
q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6ur
q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6ur
q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6ur
q6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6urq6ur
q6urq6urq6urq6urq6urq6urq6s=";

    fn pem(body: &str) -> String {
        format!("{BEGIN}\n{body}\n{END}\n")
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wg-ca-bundle-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn keeps_only_wellformed_certificates() {
        let text = format!(
            "subject=CN=Junk\n{}",
            [
                pem(DER_260),
                // A text dump whose block body is not base64.
                format!("{BEGIN}\nsubject=CN=No\n{END}\n"),
                // Base64 that is not a DER SEQUENCE.
                pem("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
                // A truncated certificate: declared length exceeds the body.
                pem("MIIBAAABAgME"),
            ]
            .join("")
        );
        let certs = certificates_in(text.as_bytes());
        assert_eq!(certs.len(), 1, "only the real block survives");
        assert_eq!(certs[0][0], 0x30);
        assert_eq!(certs[0].len(), 260);
    }

    #[test]
    fn deduplicates_and_is_independent_of_source_order() {
        let a = pem(DER_260);
        let b = pem(DER_260_B);
        let forward = [a.as_str(), b.as_str(), a.as_str()];
        let reverse = [a.as_str(), a.as_str(), b.as_str()];

        let bundle_of = |files: &[&str]| {
            let mut set = BTreeSet::new();
            for f in files {
                set.extend(certificates_in(f.as_bytes()));
            }
            let bundle = finish(set, vec!["test"]);
            (bundle.certs(), bundle.bytes().to_vec())
        };
        let (certs, bytes) = bundle_of(&forward);
        assert_eq!(certs, 2, "the repeated certificate collapses");
        assert_eq!(bytes, bundle_of(&reverse).1, "output is order independent");
        assert_eq!(bytes, bundle_of(&forward).1, "output is stable across runs");
    }

    #[test]
    fn reads_a_directory_of_one_certificate_per_file() {
        let dir = scratch_dir("dir");
        std::fs::write(dir.join("a.0"), format!("# CA\n{}", pem(DER_260))).unwrap();
        std::fs::write(dir.join("b.1"), pem(DER_260_B)).unwrap();
        // A key and a text dump in the same directory must not be trusted.
        std::fs::write(dir.join("c.2"), "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n")
            .unwrap();
        std::fs::write(dir.join("d.3"), "not a pem at all").unwrap();

        let certs = read_dir_certs(&dir);
        assert_eq!(certs.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_sources_produce_no_bundle() {
        assert!(read_file_certs(Path::new("/nonexistent/wg/ca.pem")).is_none());
        assert!(read_dir_certs(Path::new("/nonexistent/wg/dir")).is_empty());
    }

    #[test]
    fn serves_only_the_virtual_ca_paths() {
        assert!(is_virtual_path(VIRTUAL_PATH));
        assert!(is_virtual_path("/etc/ssl/certs/ca-certificates.crt"));
        assert!(!is_virtual_path("/etc/passwd"));
        // A path that merely ends the same way must not be answered.
        assert!(!is_virtual_path("/data/local/tmp/etc/ssl/cert.pem"));

        assert!(serve("/etc/passwd").is_none());
        // Whether a bundle exists depends on this machine's trust store; the
        // contract is that every alias answers exactly like the main path.
        let available = load().is_some();
        for path in ALIAS_PATHS {
            assert_eq!(serve(path).is_some(), available, "{path}");
        }
        if let Some(bundle) = load() {
            let served = serve(VIRTUAL_PATH).unwrap();
            assert_eq!(served.len(), bundle.len());
            assert_eq!(served.certs(), bundle.certs());
            assert!(served.len() > 0 && served.bytes().starts_with(BEGIN.as_bytes()));
            for alias in ALIAS_PATHS {
                assert_eq!(serve(alias).unwrap().bytes(), served.bytes());
            }
        }
    }

    /// Real roots from this machine, no network: the produced bundle must parse
    /// back into the same certificates, at the size the guest's `stat` reports.
    #[test]
    fn real_system_bundle_round_trips() {
        let Some(bundle) = build() else {
            eprintln!("[ca_bundle_serve] skipped: no local trust roots on this host");
            return;
        };
        let reparsed = certificates_in(bundle.bytes());
        assert_eq!(reparsed.len(), bundle.certs());
        for der in &reparsed {
            assert_eq!(decode_certificate(&base64_encode(der)).as_deref(), Some(der.as_slice()));
        }
        assert!(bundle.len() > 0);
        eprintln!(
            "[ca_bundle_serve] certs={} bytes={} sources={}",
            bundle.certs(),
            bundle.len(),
            bundle.sources().join(",")
        );
    }

    /// End to end against a real host: the served bytes are used as the trust
    /// store for a real TLS handshake, so a wrong or malformed bundle fails the
    /// chain instead of passing a parse-only check. Opt-in because CI has no
    /// network and no openssl on every runner:
    /// `WINEGLASS_NET_TESTS=1 /tmp/wg-build.sh test -p wineglass-host --offline --locked ca_bundle -- --nocapture`
    #[test]
    fn real_host_chain_verifies_against_the_served_bundle() {
        if std::env::var_os("WINEGLASS_NET_TESTS").is_none() {
            eprintln!("[ca_bundle_serve] skipped real-host test; set WINEGLASS_NET_TESTS=1");
            return;
        }
        let Some(bundle) = serve(VIRTUAL_PATH) else {
            eprintln!("[ca_bundle_serve] skipped real-host test: no local trust roots");
            return;
        };
        let dir = scratch_dir("e2e");
        let ca = dir.join("cert.pem");
        std::fs::write(&ca, bundle.bytes()).unwrap();

        let output = std::process::Command::new("openssl")
            .args(["s_client", "-connect", "example.com:443", "-servername", "example.com"])
            .arg("-CAfile")
            .arg(&ca)
            .args(["-verify_return_error", "-brief"])
            .stdin(std::process::Stdio::null())
            .output()
            .expect("run openssl s_client");
        // `s_client -brief` writes its summary to stderr, so read both streams
        // rather than depending on which one this openssl build picked.
        let mut report = String::from_utf8_lossy(&output.stdout).into_owned();
        report.push_str(&String::from_utf8_lossy(&output.stderr));
        eprintln!(
            "[ca_bundle_serve] openssl exit={} verification_ok={} report={}",
            output.status,
            report.contains("Verification: OK"),
            report
        );
        assert!(
            report.contains("Verification: OK"),
            "real certificate chain did not verify against the served bundle: {report}"
        );
        assert!(
            output.status.success(),
            "openssl s_client failed: {}",
            output.status
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
