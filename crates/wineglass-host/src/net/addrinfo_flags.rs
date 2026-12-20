//! `getaddrinfo` flag semantics that must be decided before any host request.
//!
//! Two Darwin/POSIX hints change the answer without consulting DNS:
//! - `AI_NUMERICHOST` forbids name resolution outright. A non-numeric node must
//!   fail with `EAI_NONAME` and must never reach the resolver (no NSS, no
//!   search suffix, no mDNS, no host leak of a guest-supplied label).
//! - `AI_PASSIVE` with a null node selects wildcard addresses for a future
//!   `bind`, while a null node without it selects loopback for a future
//!   `connect`. `AI_PASSIVE` is ignored when a node is supplied.
//!
//! Deciding this here keeps the guest stub's marshalling code free of address
//! policy and gives [`crate::net::bounded_dns`] the separate strict numeric
//! parser it documents: `bounded_dns` rejects every numeric spelling so that an
//! attacker-controlled string can never reach the OS resolver, and callers use
//! this module instead.
//!
//! Nothing here dials, binds, or grants permission; it only produces inert
//! candidate metadata. Bind and connect policy is enforced again at use.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// `AI_PASSIVE`: null node yields wildcard addresses for `bind`.
pub const AI_PASSIVE: u32 = 0x0000_0001;
/// `AI_CANONNAME`: request a canonical name (not decided here).
pub const AI_CANONNAME: u32 = 0x0000_0002;
/// `AI_NUMERICHOST`: node must already be a numeric address; never resolve.
pub const AI_NUMERICHOST: u32 = 0x0000_0004;
/// `AI_ADDRCONFIG`: only configured families (a resolver concern, not ours).
pub const AI_ADDRCONFIG: u32 = 0x0000_0400;
/// `AI_NUMERICSERV`: service must be numeric (parsed by the caller).
pub const AI_NUMERICSERV: u32 = 0x0000_1000;

/// Darwin `EAI_NONAME`, returned when `AI_NUMERICHOST` rejects a node.
pub const EAI_NONAME: i32 = 8;

/// Address family filter from `hints.ai_family`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// `AF_UNSPEC`: both families, IPv6 first for Darwin list order.
    Unspecified,
    /// `AF_INET`.
    V4,
    /// `AF_INET6`.
    V6,
}

impl Family {
    pub fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Unspecified),
            2 => Some(Self::V4),
            30 => Some(Self::V6),
            _ => None,
        }
    }

    fn allows(self, addr: &IpAddr) -> bool {
        match self {
            Self::Unspecified => true,
            Self::V4 => addr.is_ipv4(),
            Self::V6 => addr.is_ipv6(),
        }
    }
}

/// A node string that parsed as a numeric address, with an optional IPv6 zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumericHost {
    pub addr: IpAddr,
    /// Interface name from `fe80::1%wlan0`; `sin6_scope_id` is the caller's job.
    pub zone: Option<String>,
}

/// What the caller must do to turn a `getaddrinfo` request into candidates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Numeric node: these addresses are already complete. No host request.
    Numeric(NumericHost),
    /// Null node: wildcard (`AI_PASSIVE`) or loopback addresses, IPv6 first.
    Local(Vec<SocketAddr>),
    /// A hostname that still needs the bounded resolver, which applies the
    /// name allow policy and re-checks every returned route.
    Lookup(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericError {
    /// Not an address in any accepted spelling.
    Malformed,
    /// Empty or oversized `%zone` suffix.
    BadZone,
}

/// Parse a node as a numeric address without touching the resolver.
///
/// Only `inet_pton`-style spellings are accepted. Darwin's `AI_NUMERICHOST`
/// treats the node as "a numeric string defining an IPv4 or IPv6 address", and
/// its `inet_pton` additionally understands a `%scope` suffix for numeric IPv6,
/// which the guest passes for link-local targets; Apple's `getaddrinfo(3)` man
/// page documents that form and notes it supports only link-local addresses,
/// so a scope on any other address is rejected here as well.
///
/// Deliberate divergence from some libcs: legacy `inet_aton` shorthand such as
/// `127.1`, `0x7f.0.0.1`, `010.0.0.1` and `0177.0.0.1` is rejected. Those
/// spellings mean different addresses under octal, hex and DNS rules, so
/// silently reinterpreting guest text is worse than failing; mainstream macOS
/// runtimes reject them for the same reason.
pub fn numeric_host(host: &str) -> Result<NumericHost, NumericError> {
    if host.is_empty() || host.len() > 255 {
        return Err(NumericError::Malformed);
    }
    let (address, zone) = match host.split_once('%') {
        Some((address, zone)) => {
            if zone.is_empty() || zone.len() > 63 || !zone.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(NumericError::BadZone);
            }
            (address, Some(zone.to_owned()))
        }
        None => (host, None),
    };
    let addr: IpAddr = address.parse().map_err(|_| NumericError::Malformed)?;
    if zone.is_some() && !is_link_local(&addr) {
        // Darwin documents its scope-id form for link-local addresses only.
        return Err(NumericError::BadZone);
    }
    Ok(NumericHost { addr, zone })
}

/// `fe80::/10`, the only family Darwin accepts a scope suffix on.
fn is_link_local(addr: &IpAddr) -> bool {
    match addr {
        IpAddr::V6(ip) => ip.segments()[0] & 0xffc0 == 0xfe80,
        IpAddr::V4(_) => false,
    }
}

/// Map a scope suffix to `sin6_scope_id`.
///
/// Darwin accepts either an interface name (`fe80::1%en0`) or a link index
/// (`fe80::1%1`). A numeric suffix is the index already; a name goes through
/// the platform's interface lookup. Returns `None` when the interface does not
/// exist, which the caller must report as `EAI_NONAME` rather than publishing a
/// scope of zero, because scope zero means "default zone" and would silently
/// change which link the guest talks to.
#[cfg(unix)]
pub fn scope_index(zone: &str) -> Option<u32> {
    if let Ok(index) = zone.parse::<u32>() {
        return (index != 0).then_some(index);
    }
    let name = std::ffi::CString::new(zone).ok()?;
    // SAFETY: `name` is a valid NUL-terminated string for the duration of the
    // call, and if_nametoindex only reads it.
    let index = unsafe { if_nametoindex(name.as_ptr()) };
    (index != 0).then_some(index)
}

#[cfg(unix)]
extern "C" {
    fn if_nametoindex(ifname: *const std::os::raw::c_char) -> u32;
}

#[cfg(not(unix))]
pub fn scope_index(_zone: &str) -> Option<u32> {
    None
}

/// Turn a parsed numeric host into the socket address the guest will receive.
///
/// This is the last step of the numeric path: no resolver, no policy decision,
/// just the Darwin fields. An unresolvable scope fails instead of yielding a
/// wildcard-scope socket.
pub fn numeric_socket(host: &NumericHost, port: u16) -> Option<SocketAddr> {
    match (host.addr, host.zone.as_deref()) {
        (IpAddr::V4(ip), None) => Some(SocketAddr::new(ip.into(), port)),
        (IpAddr::V6(ip), None) => Some(SocketAddr::new(ip.into(), port)),
        (IpAddr::V6(ip), Some(zone)) => {
            let index = scope_index(zone)?;
            Some(SocketAddr::V6(std::net::SocketAddrV6::new(
                ip, port, 0, index,
            )))
        }
        (IpAddr::V4(_), Some(_)) => None,
    }
}

/// Decide a `getaddrinfo` request from its node, port and hint flags.
///
/// Returns `Err(EAI_NONAME)` exactly when `AI_NUMERICHOST` is set and the node
/// is not numeric; no resolver is contacted in that case or in any numeric
/// case, which is the whole point of the flag.
pub fn plan(
    node: Option<&str>,
    port: u16,
    family: Family,
    flags: u32,
) -> Result<Plan, i32> {
    let numeric_only = flags & AI_NUMERICHOST != 0;
    let passive = flags & AI_PASSIVE != 0;
    match node {
        Some(node) => match numeric_host(node) {
            Ok(host) => Ok(Plan::Numeric(host)),
            // A string that was meant as an address but does not parse must not
            // reach DNS: `010.1.1.1`, `1.2.3.4.5` and `fe80::1%` would otherwise
            // become resolver-dependent, ambiguous answers. `AI_NUMERICHOST`
            // rejects every non-numeric node the same way.
            Err(_) if numeric_only || looks_numeric(node) => Err(EAI_NONAME),
            Err(_) => Ok(Plan::Lookup(node.to_owned())),
        },
        None => {
            let v4 = if passive {
                Ipv4Addr::UNSPECIFIED
            } else {
                Ipv4Addr::LOCALHOST
            };
            let v6 = if passive {
                Ipv6Addr::UNSPECIFIED
            } else {
                Ipv6Addr::LOCALHOST
            };
            let mut addresses = Vec::with_capacity(2);
            for candidate in [IpAddr::V6(v6), IpAddr::V4(v4)] {
                if family.allows(&candidate) {
                    addresses.push(SocketAddr::new(candidate, port));
                }
            }
            Ok(Plan::Local(addresses))
        }
    }
}

/// Cheap syntactic test for "this was meant to be an address".
///
/// Public so the guest `getaddrinfo` path can reject an ambiguous numeric
/// spelling (`010.1.1.1`, `1.2.3.4.5`) as `EAI_NONAME` without duplicating the
/// rule, which is what makes it resolver-independent instead of
/// resolver-dependent. An empty node is not numeric.
///
/// Kept deliberately narrow: a leading digit plus only address characters, or
/// a `%` zone, or more than one dot. Anything else is a hostname and may reach
/// the bounded resolver, which applies the real name policy.
pub fn looks_numeric(node: &str) -> bool {
    if node.contains('%') {
        return true;
    }
    let Some(&first) = node.as_bytes().first() else {
        return false;
    };
    if first.is_ascii_digit() {
        let allowed = node
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'.' || b == b':');
        if allowed {
            return true;
        }
    }
    node.contains(':')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn v4(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn numeric_host_accepts_inet_pton_spellings_only() {
        assert_eq!(
            numeric_host("1.1.1.1"),
            Ok(NumericHost {
                addr: v4("1.1.1.1"),
                zone: None
            })
        );
        assert_eq!(
            numeric_host("2606:4700:4700::1111"),
            Ok(NumericHost {
                addr: v4("2606:4700:4700::1111"),
                zone: None
            })
        );
        assert_eq!(
            numeric_host("::ffff:192.0.2.7"),
            Ok(NumericHost {
                addr: v4("::ffff:192.0.2.7"),
                zone: None
            })
        );
        assert_eq!(
            numeric_host("fe80::1%wlan0"),
            Ok(NumericHost {
                addr: v4("fe80::1"),
                zone: Some("wlan0".into())
            })
        );
        // Numeric scope ids reach us from apps that use the link index.
        assert_eq!(
            numeric_host("fe80::1%1"),
            Ok(NumericHost {
                addr: v4("fe80::1"),
                zone: Some("1".into())
            })
        );
        for bad in [
            "",
            "127.1",
            "0x7f.0.0.1",
            "0177.0.0.1",
            "1.2.3.4.5",
            "1.2.3.256",
            "localhost",
            "example.com",
            "1.1.1.1%eth0",
            // Darwin supports the scope form for link-local only.
            "2001:db8::1%en0",
            "::1%",
            "fe80::1%",
        ] {
            assert!(numeric_host(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn ai_numerichost_never_resolves() {
        assert_eq!(
            plan(Some("example.com"), 80, Family::Unspecified, AI_NUMERICHOST),
            Err(EAI_NONAME)
        );
        assert_eq!(
            plan(Some("localhost"), 80, Family::Unspecified, AI_NUMERICHOST),
            Err(EAI_NONAME)
        );
        // Ambiguous legacy spelling: rejected rather than resolved.
        assert_eq!(
            plan(Some("010.1.1.1"), 80, Family::Unspecified, AI_NUMERICHOST),
            Err(EAI_NONAME)
        );
        assert_eq!(
            plan(Some("8.8.8.8"), 53, Family::Unspecified, AI_NUMERICHOST),
            Ok(Plan::Numeric(NumericHost {
                addr: v4("8.8.8.8"),
                zone: None
            }))
        );
        // Without the flag a hostname is eligible for the bounded resolver, and
        // a numeric node still skips it.
        assert_eq!(
            plan(Some("example.com"), 80, Family::Unspecified, 0),
            Ok(Plan::Lookup("example.com".into()))
        );
        assert_eq!(
            plan(Some("9.9.9.9"), 80, Family::Unspecified, 0),
            Ok(Plan::Numeric(NumericHost {
                addr: v4("9.9.9.9"),
                zone: None
            }))
        );
    }

    #[test]
    fn ai_passive_selects_wildcard_and_null_without_it_selects_loopback() {
        assert_eq!(
            plan(None, 443, Family::Unspecified, AI_PASSIVE),
            Ok(Plan::Local(vec![
                "[::]:443".parse().unwrap(),
                "0.0.0.0:443".parse().unwrap()
            ]))
        );
        assert_eq!(
            plan(None, 443, Family::Unspecified, 0),
            Ok(Plan::Local(vec![
                "[::1]:443".parse().unwrap(),
                "127.0.0.1:443".parse().unwrap()
            ]))
        );
        assert_eq!(
            plan(None, 0, Family::V4, AI_PASSIVE),
            Ok(Plan::Local(vec!["0.0.0.0:0".parse().unwrap()]))
        );
        assert_eq!(
            plan(None, 0, Family::V6, 0),
            Ok(Plan::Local(vec!["[::1]:0".parse().unwrap()]))
        );
        // AI_PASSIVE is ignored once a node is present.
        assert_eq!(
            plan(Some("192.0.2.9"), 80, Family::Unspecified, AI_PASSIVE),
            Ok(Plan::Numeric(NumericHost {
                addr: v4("192.0.2.9"),
                zone: None
            }))
        );
        // Both flags together with a numeric node is still just the literal.
        assert_eq!(
            plan(
                Some("192.0.2.9"),
                80,
                Family::Unspecified,
                AI_PASSIVE | AI_NUMERICHOST
            ),
            Ok(Plan::Numeric(NumericHost {
                addr: v4("192.0.2.9"),
                zone: None
            }))
        );
    }

    /// Real interfaces on this machine: a link index must resolve through the
    /// platform lookup, and an unknown one must not silently become scope zero.
    #[test]
    fn scope_suffix_resolves_to_a_real_link_index() {
        assert_eq!(scope_index("1"), Some(1));
        assert_eq!(scope_index("0"), None, "zero means default zone");
        assert_eq!(scope_index(""), None);
        assert_eq!(scope_index("wineglass-no-such-if"), None);
        // Loopback is named `lo` on Linux and `lo0` on Darwin.
        let loopback = ["lo", "lo0"]
            .into_iter()
            .find_map(|name| scope_index(name).map(|index| (name, index)));
        let (name, index) = loopback.expect("no loopback interface index");
        assert!(index > 0);

        let host = numeric_host(&format!("fe80::1%{name}")).unwrap();
        let socket = numeric_socket(&host, 8080).expect("scope should resolve");
        assert_eq!(socket.port(), 8080);
        match socket {
            SocketAddr::V6(v6) => {
                assert_eq!(v6.scope_id(), index);
                assert_eq!(v6.ip().segments()[0], 0xfe80);
            }
            SocketAddr::V4(_) => panic!("link-local IPv6 became IPv4"),
        }

        let bogus = numeric_host("fe80::1%wineglass-no-such-if").unwrap();
        assert_eq!(numeric_socket(&bogus, 8080), None);
        assert_eq!(
            numeric_socket(&numeric_host("1.1.1.1").unwrap(), 80),
            Some("1.1.1.1:80".parse().unwrap())
        );
    }

    /// Real sockets on this machine: the passive wildcard from a null node is
    /// bindable, and the numeric path yields a dialable loopback peer. No DNS
    /// is involved at either end, so this measures the flags end to end.
    #[test]
    fn passive_wildcard_binds_and_numeric_host_connects() {
        let Plan::Local(bind) = plan(None, 0, Family::V4, AI_PASSIVE).unwrap() else {
            panic!("expected local wildcard plan");
        };
        assert_eq!(bind[0].ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let listener = TcpListener::bind(bind[0]).expect("bind wildcard");
        let port = listener.local_addr().unwrap().port();
        assert_ne!(port, 0);

        let Plan::Numeric(peer) = plan(
            Some("127.0.0.1"),
            port,
            Family::V4,
            AI_NUMERICHOST,
        )
        .unwrap() else {
            panic!("expected numeric plan");
        };
        let target = SocketAddr::new(peer.addr, port);

        let (read, write) = std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut byte = [0u8; 4];
                stream.read_exact(&mut byte).expect("read");
                stream.write_all(&byte).expect("echo");
                byte
            });
            let mut client = std::net::TcpStream::connect(target).expect("connect numeric");
            client.write_all(b"okay").expect("write");
            let mut echo = [0u8; 4];
            client.read_exact(&mut echo).expect("read echo");
            (echo, server.join().expect("server"))
        });
        assert_eq!(&read, b"okay");
        assert_eq!(&write, b"okay");
    }
}
