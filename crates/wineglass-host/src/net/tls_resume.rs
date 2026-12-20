//! TLS session resumption for the in-process rustls transport.
//!
//! Android has no OS curl, so the guest's HTTPS hops run on rustls and this
//! process owns the TLS session cache. rustls resumes sessions by default, but
//! the transport could neither bound nor observe it: every `ClientConfig` it
//! built carried its own private store, and nothing reported whether a hop had
//! been resumed or paid for a full handshake.
//!
//! This module gives the transport one shared, bounded, instrumented session
//! store, plus a single log line and a counter snapshot that say what actually
//! happened on the wire. It holds only rustls session tickets and key-exchange
//! hints, in memory, capped at [`SESSION_CACHE_CAPACITY`] server names, and it
//! never touches disk.
//!
//! Early data (TLS 1.3 0-RTT) is deliberately not requested. A resumed
//! handshake already removes the certificate exchange and its signature; 0-RTT
//! would additionally let a replayed request reach the origin, which is a worse
//! trade for a guest that may retry.
use rustls::client::{
    ClientSessionMemoryCache, ClientSessionStore, Resumption, Tls12ClientSessionValue,
    Tls13ClientSessionValue,
};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, HandshakeKind, NamedGroup};
use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

/// How many servers keep a resumable session. A phone app talks to a handful
/// of origins; the bound is what keeps a long-lived process from growing a
/// cache for every host a guest ever contacted.
pub const SESSION_CACHE_CAPACITY: usize = 64;

/// rustls sizes its client session cache in ticket slots, not servers:
/// `ClientSessionMemoryCache::new(size)` keeps `size / 8` servers rounded up,
/// because one server may hold up to eight TLS 1.3 tickets. Passing the server
/// count straight through would have quietly kept eight servers, not
/// [`SESSION_CACHE_CAPACITY`], so the slot count is derived here instead.
const TICKETS_PER_SERVER: usize = 8;

/// One diagnostic line per handshake, capped so a looping guest cannot flood
/// the log. Matches the transport's own per-hop cap.
const LOG_LIMIT: usize = 256;

/// Cache hits and stores, counted where rustls actually asks for them.
struct SessionStore {
    sessions: ClientSessionMemoryCache,
    stored: AtomicU64,
    offered: AtomicU64,
}

impl SessionStore {
    fn new(capacity: usize) -> Self {
        Self {
            // Slots, not servers: see `TICKETS_PER_SERVER`.
            sessions: ClientSessionMemoryCache::new(capacity.saturating_mul(TICKETS_PER_SERVER)),
            stored: AtomicU64::new(0),
            offered: AtomicU64::new(0),
        }
    }
}

// The inner cache keeps its own key material; printing it would put session
// state in a log, so the type name is all a debug format may show.
impl fmt::Debug for SessionStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionStore")
            .field("servers", &SESSION_CACHE_CAPACITY)
            .finish_non_exhaustive()
    }
}

impl ClientSessionStore for SessionStore {
    fn set_kx_hint(&self, server_name: ServerName<'static>, group: NamedGroup) {
        self.sessions.set_kx_hint(server_name, group);
    }

    fn kx_hint(&self, server_name: &ServerName<'_>) -> Option<NamedGroup> {
        self.sessions.kx_hint(server_name)
    }

    fn set_tls12_session(&self, server_name: ServerName<'static>, value: Tls12ClientSessionValue) {
        self.sessions.set_tls12_session(server_name, value);
        self.stored.fetch_add(1, Ordering::Relaxed);
    }

    fn tls12_session(&self, server_name: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
        let value = self.sessions.tls12_session(server_name);
        if value.is_some() {
            self.offered.fetch_add(1, Ordering::Relaxed);
        }
        value
    }

    fn remove_tls12_session(&self, server_name: &ServerName<'static>) {
        self.sessions.remove_tls12_session(server_name);
    }

    fn insert_tls13_ticket(
        &self,
        server_name: ServerName<'static>,
        value: Tls13ClientSessionValue,
    ) {
        self.sessions.insert_tls13_ticket(server_name, value);
        self.stored.fetch_add(1, Ordering::Relaxed);
    }

    fn take_tls13_ticket(
        &self,
        server_name: &ServerName<'static>,
    ) -> Option<Tls13ClientSessionValue> {
        let value = self.sessions.take_tls13_ticket(server_name);
        if value.is_some() {
            self.offered.fetch_add(1, Ordering::Relaxed);
        }
        value
    }
}

/// Counts of what the transport actually did, for the host shell to surface
/// and for a device log to corroborate. All values are process-wide since the
/// session store is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResumptionStats {
    /// Handshakes whose outcome was known and therefore counted.
    pub handshakes: u64,
    /// Handshakes completed from a stored session (TLS 1.2 session id/ticket or
    /// TLS 1.3 pre-shared key) instead of a full certificate exchange.
    pub resumed: u64,
    /// Handshakes that exchanged certificates because no usable session
    /// existed, or the server declined to resume.
    pub full: u64,
    /// Sessions learned from a completed handshake and kept for later.
    pub sessions_stored: u64,
    /// Sessions looked up and handed to rustls. A lookup is not a promise: the
    /// server may still refuse, which shows up in `full`.
    pub sessions_offered: u64,
}

static HANDSHAKES: AtomicU64 = AtomicU64::new(0);
static RESUMED: AtomicU64 = AtomicU64::new(0);
static FULL: AtomicU64 = AtomicU64::new(0);

fn store() -> &'static Arc<SessionStore> {
    static STORE: OnceLock<Arc<SessionStore>> = OnceLock::new();
    STORE.get_or_init(|| Arc::new(SessionStore::new(SESSION_CACHE_CAPACITY)))
}

/// Points a client config at the shared session store, enabling resumption for
/// every connection it builds. Call once on the config the transport hands to
/// `ClientConnection::new`; the config is otherwise untouched, so ALPN,
/// versions and trust roots keep exactly the values the transport chose.
pub fn configure(config: &mut ClientConfig) {
    let store: Arc<dyn ClientSessionStore> = store().clone();
    config.resumption = Resumption::store(store);
}

/// Records the outcome of one completed handshake and logs it as a single line.
/// Returns whether the handshake was resumed.
///
/// The transport calls this once per hop after the handshake, where the
/// connection is still in hand, because `handshake_kind` is only settled once
/// the handshake has finished. Before that it is unknown, and an unknown
/// outcome is neither counted nor claimed.
pub fn note_handshake(connection: &ClientConnection) -> bool {
    let resumed = match connection.handshake_kind() {
        Some(HandshakeKind::Resumed) => true,
        Some(_) => false,
        None => {
            emit("unknown");
            return false;
        }
    };
    if resumed {
        RESUMED.fetch_add(1, Ordering::Relaxed);
    } else {
        FULL.fetch_add(1, Ordering::Relaxed);
    }
    HANDSHAKES.fetch_add(1, Ordering::Relaxed);
    emit(if resumed { "resumed" } else { "full" });
    resumed
}

/// A consistent-enough snapshot for a UI or a log line. Each field is read
/// once; a handshake finishing mid-read may land in a later snapshot, which is
/// harmless for counters that only ever grow.
pub fn stats() -> ResumptionStats {
    let store = store();
    ResumptionStats {
        handshakes: HANDSHAKES.load(Ordering::Relaxed),
        resumed: RESUMED.load(Ordering::Relaxed),
        full: FULL.load(Ordering::Relaxed),
        sessions_stored: store.stored.load(Ordering::Relaxed),
        sessions_offered: store.offered.load(Ordering::Relaxed),
    }
}

/// One line per handshake, always on: the point of the feature is that a device
/// log can show whether a repeated connection to one host resumed. Counts and a
/// verdict only, never a host name, ticket or key material.
fn emit(kind: &'static str) {
    static EMITTED: AtomicUsize = AtomicUsize::new(0);
    if EMITTED.fetch_add(1, Ordering::Relaxed) >= LOG_LIMIT {
        return;
    }
    let stats = stats();
    eprintln!(
        "[wineglass:guest-https] transport=tls tls_resume={} handshakes={} resumed={} full={} sessions_stored={} sessions_offered={}",
        kind, stats.handshakes, stats.resumed, stats.full, stats.sessions_stored, stats.sessions_offered,
    );
}
#[cfg(test)]
mod tests {
    //! Proves resumption on the wire rather than in a mock: a real rustls
    //! server on loopback, a real certificate chain, two real handshakes, and
    //! the handshake kind both peers actually settled on.
    //!
    //! The certificates are throwaway test material generated for this module
    //! (EC P-256, 100-year validity, valid only for the three `.localhost`
    //! names and 127.0.0.1). They sign nothing a real client would trust.
    use super::*;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::server::{ServerConnection, ServerSessionMemoryCache};
    use rustls::{RootCertStore, ServerConfig, StreamOwned, SupportedProtocolVersion};
    use std::io::{ErrorKind, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    /// `CA_CERT_DER`: test-only PKI material, see the module comment.
    const CA_CERT_DER: &[u8] = &[
        0x30, 0x82, 0x01, 0x9c, 0x30, 0x82, 0x01, 0x42, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14,
        0x28, 0xaf, 0x6a, 0x55, 0x35, 0x9c, 0xd2, 0x98, 0xcd, 0xe4, 0xa0, 0xf6, 0xc3, 0x7c, 0x72,
        0x42, 0xa0, 0x29, 0x4c, 0x98, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04,
        0x03, 0x02, 0x30, 0x2b, 0x31, 0x29, 0x30, 0x27, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x20,
        0x57, 0x69, 0x6e, 0x65, 0x67, 0x6c, 0x61, 0x73, 0x73, 0x20, 0x54, 0x4c, 0x53, 0x20, 0x72,
        0x65, 0x73, 0x75, 0x6d, 0x70, 0x74, 0x69, 0x6f, 0x6e, 0x20, 0x74, 0x65, 0x73, 0x74, 0x20,
        0x43, 0x41, 0x30, 0x20, 0x17, 0x0d, 0x32, 0x36, 0x31, 0x32, 0x32, 0x30, 0x32, 0x30, 0x35,
        0x33, 0x32, 0x34, 0x5a, 0x18, 0x0f, 0x32, 0x31, 0x32, 0x36, 0x31, 0x31, 0x32, 0x36, 0x32,
        0x30, 0x35, 0x33, 0x32, 0x34, 0x5a, 0x30, 0x2b, 0x31, 0x29, 0x30, 0x27, 0x06, 0x03, 0x55,
        0x04, 0x03, 0x0c, 0x20, 0x57, 0x69, 0x6e, 0x65, 0x67, 0x6c, 0x61, 0x73, 0x73, 0x20, 0x54,
        0x4c, 0x53, 0x20, 0x72, 0x65, 0x73, 0x75, 0x6d, 0x70, 0x74, 0x69, 0x6f, 0x6e, 0x20, 0x74,
        0x65, 0x73, 0x74, 0x20, 0x43, 0x41, 0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48,
        0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03,
        0x42, 0x00, 0x04, 0xba, 0x8a, 0x6c, 0x5d, 0xf4, 0x09, 0x02, 0x40, 0xf7, 0xd9, 0xb6, 0xa9,
        0x02, 0xcd, 0xd2, 0x3a, 0x54, 0x84, 0x95, 0x5b, 0x95, 0x2a, 0xec, 0xfc, 0x46, 0x79, 0x9a,
        0x6b, 0xda, 0x88, 0x3e, 0xa9, 0xd0, 0xbb, 0x73, 0xf6, 0xb6, 0x59, 0x71, 0x09, 0x85, 0x7a,
        0x1c, 0xfb, 0x49, 0xc9, 0x46, 0x47, 0xdc, 0xd2, 0x7b, 0xaf, 0xaf, 0xb2, 0x60, 0xc4, 0x4f,
        0x85, 0xba, 0x19, 0x8a, 0x19, 0xbe, 0xbc, 0xa3, 0x42, 0x30, 0x40, 0x30, 0x1d, 0x06, 0x03,
        0x55, 0x1d, 0x0e, 0x04, 0x16, 0x04, 0x14, 0xf4, 0xac, 0x9e, 0x1d, 0x24, 0xdf, 0xec, 0xac,
        0x81, 0xeb, 0x56, 0x02, 0xb8, 0x7b, 0xf8, 0xaa, 0xe9, 0xed, 0xe3, 0x57, 0x30, 0x0f, 0x06,
        0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff, 0x04, 0x05, 0x30, 0x03, 0x01, 0x01, 0xff, 0x30,
        0x0e, 0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01, 0xff, 0x04, 0x04, 0x03, 0x02, 0x01, 0x06,
        0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x03, 0x48, 0x00,
        0x30, 0x45, 0x02, 0x20, 0x4a, 0x2d, 0x43, 0xc0, 0x68, 0x24, 0x50, 0x54, 0xb6, 0x7e, 0x55,
        0xad, 0x6f, 0xcd, 0x4a, 0x67, 0xe9, 0x31, 0x8a, 0xe1, 0x98, 0x03, 0x8d, 0x5e, 0xf8, 0x5a,
        0x40, 0x9d, 0xce, 0xfb, 0xda, 0x13, 0x02, 0x21, 0x00, 0xdb, 0xae, 0x88, 0x72, 0x21, 0xfb,
        0x57, 0xcf, 0x3a, 0xce, 0x36, 0x70, 0xbc, 0x05, 0x9d, 0x07, 0xad, 0x98, 0xa6, 0x73, 0x21,
        0x76, 0xa3, 0x3a, 0xa6, 0xfb, 0xc3, 0x18, 0x30, 0x68, 0x83, 0x6a,
    ];

    /// `LEAF_CERT_DER`: test-only PKI material, see the module comment.
    const LEAF_CERT_DER: &[u8] = &[
        0x30, 0x82, 0x01, 0xb7, 0x30, 0x82, 0x01, 0x5c, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14,
        0x03, 0x2d, 0xf5, 0x28, 0x99, 0xbe, 0x12, 0x08, 0xf1, 0x1b, 0xdd, 0xc2, 0xa5, 0xa9, 0x8b,
        0xa3, 0xa4, 0x68, 0x78, 0xc3, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04,
        0x03, 0x02, 0x30, 0x2b, 0x31, 0x29, 0x30, 0x27, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x20,
        0x57, 0x69, 0x6e, 0x65, 0x67, 0x6c, 0x61, 0x73, 0x73, 0x20, 0x54, 0x4c, 0x53, 0x20, 0x72,
        0x65, 0x73, 0x75, 0x6d, 0x70, 0x74, 0x69, 0x6f, 0x6e, 0x20, 0x74, 0x65, 0x73, 0x74, 0x20,
        0x43, 0x41, 0x30, 0x20, 0x17, 0x0d, 0x32, 0x36, 0x31, 0x32, 0x32, 0x30, 0x32, 0x30, 0x35,
        0x33, 0x32, 0x34, 0x5a, 0x18, 0x0f, 0x32, 0x31, 0x32, 0x36, 0x31, 0x31, 0x32, 0x36, 0x32,
        0x30, 0x35, 0x33, 0x32, 0x34, 0x5a, 0x30, 0x14, 0x31, 0x12, 0x30, 0x10, 0x06, 0x03, 0x55,
        0x04, 0x03, 0x0c, 0x09, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x30, 0x59,
        0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86,
        0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0x0f, 0xb1, 0x63, 0x97, 0xa7,
        0x89, 0x26, 0x6d, 0x14, 0x55, 0xc3, 0xdb, 0xed, 0x9d, 0x6c, 0xba, 0x95, 0x38, 0xc3, 0xbc,
        0xf7, 0xc3, 0x22, 0xb8, 0x4d, 0xe0, 0xdb, 0xae, 0x23, 0xb0, 0xc5, 0xca, 0xab, 0xa6, 0xb3,
        0x2d, 0x5c, 0x64, 0x78, 0xe7, 0x23, 0x18, 0x85, 0x78, 0x13, 0x32, 0x1b, 0x45, 0xe0, 0x31,
        0x2f, 0x11, 0x2a, 0x19, 0xaf, 0xcd, 0x96, 0x84, 0x08, 0xd9, 0x70, 0xd3, 0x2b, 0xab, 0xa3,
        0x73, 0x30, 0x71, 0x30, 0x3c, 0x06, 0x03, 0x55, 0x1d, 0x11, 0x04, 0x35, 0x30, 0x33, 0x82,
        0x09, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x82, 0x0f, 0x74, 0x6c, 0x73,
        0x31, 0x33, 0x2e, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x82, 0x0f, 0x74,
        0x6c, 0x73, 0x31, 0x32, 0x2e, 0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x87,
        0x04, 0x7f, 0x00, 0x00, 0x01, 0x30, 0x0c, 0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff,
        0x04, 0x02, 0x30, 0x00, 0x30, 0x0e, 0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01, 0xff, 0x04,
        0x04, 0x03, 0x02, 0x07, 0x80, 0x30, 0x13, 0x06, 0x03, 0x55, 0x1d, 0x25, 0x04, 0x0c, 0x30,
        0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01, 0x30, 0x0a, 0x06, 0x08,
        0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x03, 0x49, 0x00, 0x30, 0x46, 0x02, 0x21,
        0x00, 0xf1, 0x9c, 0xd1, 0x80, 0x3f, 0xc3, 0xca, 0xe4, 0x72, 0x62, 0x9e, 0xa9, 0x8d, 0x83,
        0x9b, 0x35, 0x72, 0x3e, 0xa9, 0x5c, 0x94, 0xd9, 0x18, 0x1f, 0x68, 0x48, 0xa3, 0x36, 0x2e,
        0xb1, 0xef, 0x97, 0x02, 0x21, 0x00, 0xd6, 0xfb, 0x53, 0x3c, 0x9a, 0x61, 0x03, 0x3a, 0x6a,
        0xd3, 0x93, 0xa5, 0xb9, 0x8e, 0xf5, 0xe9, 0x5a, 0x5f, 0x72, 0x60, 0x89, 0x3a, 0xbe, 0xa0,
        0x1c, 0x91, 0xfe, 0xda, 0xd8, 0x14, 0x4f, 0xce,
    ];

    /// `LEAF_KEY_PK8`: test-only PKI material, see the module comment.
    const LEAF_KEY_PK8: &[u8] = &[
        0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d,
        0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x6d, 0x30,
        0x6b, 0x02, 0x01, 0x01, 0x04, 0x20, 0x97, 0xc4, 0x2d, 0xcb, 0x20, 0x43, 0xa4, 0xb3, 0x14,
        0x8e, 0x7a, 0x56, 0x86, 0x4b, 0x27, 0x32, 0x67, 0x89, 0x84, 0x2d, 0xa5, 0xbc, 0x5e, 0x86,
        0xa6, 0x0f, 0x06, 0x04, 0x48, 0x82, 0x0b, 0x2a, 0xa1, 0x44, 0x03, 0x42, 0x00, 0x04, 0x0f,
        0xb1, 0x63, 0x97, 0xa7, 0x89, 0x26, 0x6d, 0x14, 0x55, 0xc3, 0xdb, 0xed, 0x9d, 0x6c, 0xba,
        0x95, 0x38, 0xc3, 0xbc, 0xf7, 0xc3, 0x22, 0xb8, 0x4d, 0xe0, 0xdb, 0xae, 0x23, 0xb0, 0xc5,
        0xca, 0xab, 0xa6, 0xb3, 0x2d, 0x5c, 0x64, 0x78, 0xe7, 0x23, 0x18, 0x85, 0x78, 0x13, 0x32,
        0x1b, 0x45, 0xe0, 0x31, 0x2f, 0x11, 0x2a, 0x19, 0xaf, 0xcd, 0x96, 0x84, 0x08, 0xd9, 0x70,
        0xd3, 0x2b, 0xab,
    ];

    const IO_TIME: Duration = Duration::from_secs(10);

    /// Shipped rustls builds have no process-wide default provider installed,
    /// so every config names the provider explicitly, as the transport does.
    fn provider() -> Arc<rustls::crypto::CryptoProvider> {
        #[allow(deprecated)]
        Arc::new(rustls::crypto::ring::default_provider())
    }

    fn server_config(versions: &[&'static SupportedProtocolVersion]) -> Arc<ServerConfig> {
        let cert = CertificateDer::from(LEAF_CERT_DER.to_vec());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(LEAF_KEY_PK8.to_vec()));
        let mut config = ServerConfig::builder_with_provider(provider())
            .with_protocol_versions(versions)
            .expect("the ring provider supports the requested versions")
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .expect("the embedded test chain and key match");
        // The server half of session resumption: it must remember what it
        // issued, exactly like a production origin does.
        config.session_storage = ServerSessionMemoryCache::new(64);
        Arc::new(config)
    }

    /// A client config shaped like the transport's, with this module's store
    /// configured the same way the transport would configure it.
    fn resuming_client_config() -> Arc<ClientConfig> {
        let mut config = client_config();
        configure(&mut config);
        Arc::new(config)
    }

    fn client_config() -> ClientConfig {
        let mut roots = RootCertStore::empty();
        roots
            .add(CertificateDer::from(CA_CERT_DER.to_vec()))
            .expect("the embedded test CA parses");
        ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .expect("the ring provider supports the default versions")
            .with_root_certificates(roots)
            .with_no_client_auth()
    }

    /// What one side saw: the handshake kind it settled on, and whether this
    /// module counted it as resumed.
    struct Outcome {
        kind: Option<HandshakeKind>,
        resumed: bool,
    }

    /// One full request over TLS, framed like the transport's hop: connect,
    /// handshake, one request, read to close.
    fn request(host: &str, addr: SocketAddr, config: &Arc<ClientConfig>) -> Outcome {
        let socket = TcpStream::connect_timeout(&addr, IO_TIME).expect("loopback connect");
        socket.set_read_timeout(Some(IO_TIME)).unwrap();
        socket.set_write_timeout(Some(IO_TIME)).unwrap();
        let name = ServerName::try_from(host.to_owned()).expect("valid test server name");
        let conn = ClientConnection::new(config.clone(), name).expect("client connection");
        let mut stream = StreamOwned::new(conn, socket);
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .expect("request write");
        stream.flush().unwrap();
        let mut response = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => response.extend_from_slice(&buffer[..read]),
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => break,
                Err(error) => panic!("client read failed: {error}"),
            }
        }
        assert!(
            response.ends_with(b"\r\n\r\nok"),
            "response was not the test body: {:?}",
            String::from_utf8_lossy(&response)
        );
        let kind = stream.conn.handshake_kind();
        let resumed = note_handshake(&stream.conn);
        Outcome { kind, resumed }
    }

    /// Serves `rounds` sequential requests, returning what each handshake as
    /// seen from the server side was. Recording it there is the cross-check:
    /// a client that believed it resumed but reused nothing would disagree.
    fn serve(
        listener: TcpListener,
        config: Arc<ServerConfig>,
        rounds: usize,
    ) -> Vec<Option<HandshakeKind>> {
        let mut kinds = Vec::with_capacity(rounds);
        for _ in 0..rounds {
            let (socket, _) = listener.accept().expect("accept");
            socket.set_read_timeout(Some(IO_TIME)).unwrap();
            socket.set_write_timeout(Some(IO_TIME)).unwrap();
            let conn = ServerConnection::new(config.clone()).expect("server connection");
            let mut stream = StreamOwned::new(conn, socket);
            let mut buffer = [0u8; 4096];
            let read = stream.read(&mut buffer).expect("request read");
            assert!(read > 0, "client sent no request");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .expect("response write");
            stream.flush().unwrap();
            kinds.push(stream.conn.handshake_kind());
            let _ = stream.conn.send_close_notify();
            let _ = stream.flush();
        }
        kinds
    }

    /// Runs two requests to one host over one protocol version and returns
    /// what each side observed, in request order.
    fn two_requests(
        host: &str,
        versions: &[&'static SupportedProtocolVersion],
        client: Arc<ClientConfig>,
    ) -> ((Outcome, Outcome), Vec<Option<HandshakeKind>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let config = server_config(versions);
        let server = thread::spawn(move || serve(listener, config, 2));
        let first = request(host, addr, &client);
        let second = request(host, addr, &client);
        let observed = server.join().expect("server thread");
        ((first, second), observed)
    }

    #[test]
    fn a_repeated_tls13_connection_to_one_host_resumes() {
        let ((first, second), server) = two_requests(
            "tls13.localhost",
            &[&rustls::version::TLS13],
            resuming_client_config(),
        );
        assert_eq!(
            first.kind,
            Some(HandshakeKind::Full),
            "first contact cannot resume"
        );
        assert!(!first.resumed);
        assert_eq!(
            second.kind,
            Some(HandshakeKind::Resumed),
            "ticket was not reused"
        );
        assert!(second.resumed, "a resumed handshake must be counted as one");
        assert_eq!(
            server,
            vec![Some(HandshakeKind::Full), Some(HandshakeKind::Resumed)],
            "the server must agree that the second handshake resumed"
        );
    }

    #[test]
    fn a_repeated_tls12_connection_to_one_host_resumes() {
        let ((first, second), server) = two_requests(
            "tls12.localhost",
            &[&rustls::version::TLS12],
            resuming_client_config(),
        );
        assert_eq!(first.kind, Some(HandshakeKind::Full));
        assert!(!first.resumed);
        assert_eq!(second.kind, Some(HandshakeKind::Resumed));
        assert!(second.resumed);
        assert_eq!(
            server,
            vec![Some(HandshakeKind::Full), Some(HandshakeKind::Resumed)]
        );
    }

    /// The control: with resumption switched off, the same two requests to the
    /// same host do two full handshakes. Without this the tests above could
    /// pass on a server that resumes unconditionally.
    #[test]
    fn without_the_store_a_repeated_connection_stays_full() {
        let mut config = client_config();
        config.resumption = Resumption::disabled();
        let ((first, second), _) =
            two_requests("localhost", &[&rustls::version::TLS13], Arc::new(config));
        assert_eq!(first.kind, Some(HandshakeKind::Full));
        assert_eq!(second.kind, Some(HandshakeKind::Full));
        assert!(!second.resumed);
    }

    #[test]
    fn stats_only_grow_and_resumed_never_exceeds_handshakes() {
        let before = stats();
        let ((first, _), _) = two_requests(
            "tls13.localhost",
            &[&rustls::version::TLS13],
            resuming_client_config(),
        );
        let after = stats();
        assert!(after.handshakes > before.handshakes);
        assert!(after.full >= before.full);
        assert!(after.resumed >= before.resumed);
        assert!(after.resumed <= after.handshakes);
        assert!(after.sessions_stored >= before.sessions_stored);
        // One full handshake must have been counted, whatever else ran in
        // parallel, because this one was observed directly.
        assert!(!first.resumed);
        assert_eq!(first.kind, Some(HandshakeKind::Full));
    }
}
