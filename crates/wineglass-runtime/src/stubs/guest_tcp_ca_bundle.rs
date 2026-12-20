//! Virtual Mozilla/system CA bundle for the guest's OpenSSL. The host builds
//! one concatenated PEM file from certificate files (e.g. Android's
//! /system/etc/security/cacerts) and the guest sees it at `VIRTUAL_CA_PATH`.
//! This module is pure data + a `stat` shim; fopen/open must serve
//! `bundle()` bytes (see Requested integration in the agent log).
//! webpki-roots cannot be used: it carries only subject/SPKI, not X.509 DER.
use super::{stub_handler, GuestMemory, StubOutcome, StubRegistry};
use std::sync::{Arc, OnceLock};

pub const VIRTUAL_CA_PATH: &str = "/etc/ssl/cert.pem";
pub const ALIAS_PATHS: [&str; 2] = ["/etc/ssl/certs/ca-certificates.crt", "/etc/ssl/cert.pem"];
const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const END: &str = "-----END CERTIFICATE-----";
const S_IFREG_0444: u16 = 0o100444;

pub fn is_ca_bundle_path(path: &str) -> bool {
    ALIAS_PATHS.contains(&path)
}

/// Extract only well-formed CERTIFICATE blocks (drops openssl `-text` dumps).
pub fn pem_blocks(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = input;
    while let Some(start) = rest.find(BEGIN) {
        let after = &rest[start..];
        let Some(end) = after.find(END) else { break };
        let block = &after[..end + END.len()];
        let body = &block[BEGIN.len()..block.len() - END.len()];
        if !body.trim().is_empty()
            && body
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "+/=\r\n ".contains(c))
        {
            out.push(format!("{block}\n"));
        }
        rest = &after[end + END.len()..];
    }
    out
}

/// Build a deduplicated, deterministic bundle from several PEM texts.
pub fn build_bundle<'a>(files: impl IntoIterator<Item = &'a str>) -> Vec<u8> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = String::new();
    for file in files {
        for block in pem_blocks(file) {
            let key: String = block.split_whitespace().collect();
            if seen.insert(key) {
                out.push_str(&block);
            }
        }
    }
    out.into_bytes()
}

static BUNDLE: OnceLock<Arc<Vec<u8>>> = OnceLock::new();

/// Host calls this once at launch. Later calls are ignored (first wins).
pub fn set_bundle(bytes: Vec<u8>) {
    let _ = BUNDLE.set(Arc::new(bytes));
}

pub fn bundle() -> Option<Arc<Vec<u8>>> {
    BUNDLE.get().filter(|b| !b.is_empty()).cloned()
}

/// Wrap stat/lstat so the virtual bundle looks like a 0444 regular file
/// (Darwin arm64 `struct stat`: st_mode u16 @4, st_size i64 @96, 144 bytes).
pub fn install_stat(reg: &mut StubRegistry) {
    for name in ["stat", "stat$INODE64", "lstat", "lstat$INODE64"] {
        let prior = reg.registered_handler(name);
        reg.register(
            name,
            stub_handler(move |a, mem: &mut GuestMemory, out| {
                let path = mem.read_cstring(a.args[0], 1024).unwrap_or_default();
                if is_ca_bundle_path(&path) {
                    if let Some(b) = bundle() {
                        let mut st = [0u8; 144];
                        st[4..6].copy_from_slice(&S_IFREG_0444.to_le_bytes());
                        st[96..104].copy_from_slice(&(b.len() as i64).to_le_bytes());
                        return if mem.write_bytes(a.args[1], &st).is_ok() {
                            StubOutcome::Return(0)
                        } else {
                            StubOutcome::ReturnWithErrno {
                                value: u64::MAX,
                                errno: 14,
                            }
                        };
                    }
                }
                match &prior {
                    Some(p) => p.lock().unwrap()(a, mem, out),
                    None => StubOutcome::ReturnWithErrno {
                        value: u64::MAX,
                        errno: 2,
                    },
                }
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "Cert A\\n-----BEGIN CERTIFICATE-----\nQUJD\nREVG\n-----END CERTIFICATE-----\n";

    #[test]
    fn extracts_dedupes_and_drops_junk() {
        let junk = "-----BEGIN CERTIFICATE-----\n%%%\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nWFla\n-----END CERTIFICATE-----";
        let b = String::from_utf8(build_bundle([A, A, junk])).unwrap();
        assert_eq!(b.matches(BEGIN).count(), 2);
        assert!(!b.contains("Cert A") && !b.contains('%'));
        assert_eq!(build_bundle([A]), build_bundle([A, A]));
    }

    #[test]
    fn stat_reports_regular_file_only_when_bundle_loaded() {
        let mut reg = StubRegistry::new();
        reg.register(
            "stat",
            stub_handler(|_, _, _| StubOutcome::ReturnWithErrno {
                value: u64::MAX,
                errno: 2,
            }),
        );
        install_stat(&mut reg);
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_bytes(0x1000, b"/etc/ssl/cert.pem\0").unwrap();
        let args = [0x1000, 0x1100, 0, 0, 0, 0, 0, 0];
        let enoent = StubOutcome::ReturnWithErrno {
            value: u64::MAX,
            errno: 2,
        };
        assert_eq!(
            reg.dispatch("stat", args, 0, 0, 0, &mut mem).unwrap(),
            enoent
        );
        set_bundle(build_bundle([A]));
        assert_eq!(
            reg.dispatch("stat", args, 0, 0, 0, &mut mem).unwrap(),
            StubOutcome::Return(0)
        );
        assert_eq!(mem.read_u32(0x1104).unwrap() & 0xffff, 0o100444);
        assert_eq!(
            mem.read_u64(0x1160).unwrap(),
            bundle().unwrap().len() as u64
        );
        mem.write_bytes(0x1000, b"/other\0").unwrap();
        assert_eq!(
            reg.dispatch("stat", args, 0, 0, 0, &mut mem).unwrap(),
            enoent
        );
    }
}
