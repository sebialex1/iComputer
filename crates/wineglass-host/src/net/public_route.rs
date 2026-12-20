//! Public egress authorization is separate from route reachability.
use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr},
};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Nic {
    index: u32,
    luid: u64,
}

struct Assignment {
    address: IpAddr,
    width: u8,
    nic: Nic,
    usable_source: bool,
}

struct Route {
    prefix: IpAddr,
    width: u8,
    gateway: IpAddr,
    nic: Nic,
    local: bool,
}

struct Snapshot {
    assignments: Vec<Assignment>,
    routes: Vec<Route>,
    ordinary_nics: BTreeSet<Nic>,
}

/// Check existing host routing state; opens no socket and performs no DNS.
///
/// This is a conservative snapshot predicate for an immediately following,
/// direct dial of the *same* numeric address and port. It doesn't filter
/// packets or establish a security boundary against a privileged host or
/// a gateway that redirects traffic. Failed observations deny authorization;
/// no address-only fallback is used. Android has no route-table snapshot API
/// and uses the kernel's own route selection instead.
pub fn authorize(address: SocketAddr) -> bool {
    #[cfg(windows)]
    {
        authorize_using(address, windows_observe)
    }
    #[cfg(target_os = "android")]
    {
        android_authorize(address)
    }
    #[cfg(not(any(windows, target_os = "android")))]
    {
        let _ = address;
        false
    }
}

/// Android exposes no portable route table, so the kernel's source-address
/// selection stands in for the snapshot above. A UDP connect to the exact
/// numeric destination fails only when this namespace has no route to it, and
/// it sends no packet. The public-address precheck still rejects loopback,
/// private, link-local, multicast, and shared address space before the probe.
/// Unlike the Windows snapshot this cannot see a public destination that the
/// host itself owns on a local interface.
#[cfg(target_os = "android")]
fn android_authorize(address: SocketAddr) -> bool {
    super::TcpAccess::PublicOnly.check_target(address).is_ok()
        && crate::reachability::has_route(address.ip()) == Some(true)
}

fn authorize_using(address: SocketAddr, observe: impl FnOnce(IpAddr) -> Option<Snapshot>) -> bool {
    if super::TcpAccess::PublicOnly.check_target(address).is_err() {
        return false;
    }
    let ip = address.ip();
    let Some(snapshot) = observe(ip) else {
        return false;
    };

    // Don't assume globally assigned means Internet-routed: a host can own a
    // public address on a second interface, or the user's LAN can use public IP.
    if snapshot
        .assignments
        .iter()
        .any(|a| canonical(a.address) == ip || same_prefix(ip, a.address, a.width))
    {
        return false;
    }

    // Rather than reimplement changing host route-selection/ECMP rules, require
    // all matching candidates to lead to an independently validated gateway.
    // In particular a physical default must not mask a specific on-link/VPN
    // route; an ambiguous competing route denies even if it might be unused.
    let mut matched = false;
    for route in snapshot
        .routes
        .iter()
        .filter(|r| same_prefix(ip, r.prefix, r.width))
    {
        matched = true;
        if route.local
            || route.gateway == ip
            || route.gateway.is_ipv4() != ip.is_ipv4()
            || !is_gateway_unicast(route.gateway)
            || !snapshot.ordinary_nics.contains(&route.nic)
            || snapshot
                .assignments
                .iter()
                .any(|a| canonical(a.address) == route.gateway)
            || !snapshot.assignments.iter().any(|a| {
                a.nic == route.nic
                    && a.usable_source
                    && gateway_in_subnet(route.gateway, a.address, a.width)
            })
        {
            return false;
        }
    }
    matched
}

fn canonical(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(address, IpAddr::V4),
        _ => address,
    }
}

fn same_prefix(address: IpAddr, prefix: IpAddr, width: u8) -> bool {
    match (address, prefix, width) {
        (IpAddr::V4(_), IpAddr::V4(_), 0) | (IpAddr::V6(_), IpAddr::V6(_), 0) => true,
        (IpAddr::V4(a), IpAddr::V4(b), 1..=32) => {
            (u32::from(a) ^ u32::from(b)) >> (32 - width) == 0
        }
        (IpAddr::V6(a), IpAddr::V6(b), 1..=128) => {
            (u128::from(a) ^ u128::from(b)) >> (128 - width) == 0
        }
        _ => false,
    }
}

fn is_gateway_unicast(address: IpAddr) -> bool {
    match address {
        // Private v4 and link-local v6 are common ordinary LAN *routers*,
        // never approved destinations for a guest to connect to.
        IpAddr::V4(v4) => !matches!(v4.octets(), [0 | 127 | 224..=255, ..] | [169, 254, ..]),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            first & 0xffc0 == 0xfe80 || first & 0xfe00 == 0xfc00 || first & 0xe000 == 0x2000
        }
    }
}

fn gateway_in_subnet(gateway: IpAddr, source: IpAddr, width: u8) -> bool {
    if width == 0 || !same_prefix(gateway, source, width) {
        return false;
    }
    if let IpAddr::V4(v4) = gateway {
        // Neither the subnet nor its broadcast endpoint may be the gateway.
        // On /31 point-to-point networks both addresses are unicast.
        if width <= 30 {
            let host_mask = u32::MAX >> width;
            let host = u32::from(v4) & host_mask;
            return host != 0 && host != host_mask;
        }
    }
    true
}

#[cfg(windows)]
fn windows_observe(address: IpAddr) -> Option<Snapshot> {
    use std::{
        ffi::c_void,
        net::{Ipv4Addr, Ipv6Addr},
        ptr::{self, NonNull},
    };
    use windows::Win32::{
        NetworkManagement::{
            IpHelper::{
                FreeMibTable, GetIfEntry2, GetIpForwardTable2, GetUnicastIpAddressTable,
                IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, MIB_IF_ROW2, MIB_IPFORWARD_ROW2,
                MIB_UNICASTIPADDRESS_ROW,
            },
            Ndis::{
                IfOperStatusUp, MediaConnectStateConnected, NET_IF_ADMIN_STATUS_UP, NET_LUID_LH,
                TUNNEL_TYPE_NONE,
            },
        },
        Networking::WinSock::{IpDadStatePreferred, AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_INET},
    };

    struct MibTable<T>(NonNull<T>);
    impl<T> Drop for MibTable<T> {
        fn drop(&mut self) {
            // The documented OS owner hands this allocation to FreeMibTable.
            let _ = unsafe { FreeMibTable(self.0.as_ptr().cast::<c_void>()) };
        }
    }

    fn ip_from_sockaddr(value: SOCKADDR_INET) -> Option<IpAddr> {
        // The socket family discriminates the active IP Helper union fields.
        unsafe {
            match value.si_family {
                AF_INET => {
                    Some(Ipv4Addr::from(value.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()).into())
                }
                AF_INET6 => Some(Ipv6Addr::from(value.Ipv6.sin6_addr.u.Byte).into()),
                _ => None,
            }
        }
    }

    fn checked_width(ip: IpAddr, width: u8) -> Option<u8> {
        (width <= if ip.is_ipv4() { 32 } else { 128 }).then_some(width)
    }

    let mut addr_table = ptr::null_mut();
    // AF_UNSPEC deliberately checks all local addresses without disclosure.
    unsafe { GetUnicastIpAddressTable(AF_UNSPEC, &mut addr_table) }.ok()?;
    let addr_table = MibTable(NonNull::new(addr_table)?);
    let addr_count = unsafe { (*addr_table.0.as_ptr()).NumEntries } as usize;
    if addr_count == 0 || addr_count > 4096 {
        return None;
    }
    // Table is the first element in a documented flexible array containing
    // NumEntries rows. Don't manufacture a slice from its Rust [T; 1] type.
    let addr_base =
        unsafe { ptr::addr_of!((*addr_table.0.as_ptr()).Table).cast::<MIB_UNICASTIPADDRESS_ROW>() };
    let mut assignments = Vec::with_capacity(addr_count);
    for i in 0..addr_count {
        let row = unsafe { &*addr_base.add(i) };
        let address = ip_from_sockaddr(row.Address)?;
        assignments.push(Assignment {
            address,
            width: checked_width(address, row.OnLinkPrefixLength)?,
            nic: Nic {
                index: row.InterfaceIndex,
                luid: unsafe { row.InterfaceLuid.Value },
            },
            usable_source: row.DadState == IpDadStatePreferred
                && row.SkipAsSource.0 == 0
                && row.ValidLifetime != 0
                && row.PreferredLifetime != 0,
        });
    }

    let mut route_table = ptr::null_mut();
    let family = if address.is_ipv4() { AF_INET } else { AF_INET6 };
    unsafe { GetIpForwardTable2(family, &mut route_table) }.ok()?;
    let route_table = MibTable(NonNull::new(route_table)?);
    let route_count = unsafe { (*route_table.0.as_ptr()).NumEntries } as usize;
    if route_count == 0 || route_count > 8192 {
        return None;
    }
    let route_base =
        unsafe { ptr::addr_of!((*route_table.0.as_ptr()).Table).cast::<MIB_IPFORWARD_ROW2>() };

    let mut routes = Vec::new();
    let mut examined = BTreeSet::new();
    let mut ordinary_nics = BTreeSet::new();
    for i in 0..route_count {
        let row = unsafe { &*route_base.add(i) };
        let prefix = ip_from_sockaddr(row.DestinationPrefix.Prefix)?;
        if prefix.is_ipv4() != address.is_ipv4() {
            return None;
        }
        let width = checked_width(prefix, row.DestinationPrefix.PrefixLength)?;
        if !same_prefix(address, prefix, width) {
            continue;
        }
        let gateway = ip_from_sockaddr(row.NextHop)?;
        let nic = Nic {
            index: row.InterfaceIndex,
            luid: unsafe { row.InterfaceLuid.Value },
        };
        if nic.index == 0 || nic.luid == 0 || row.ValidLifetime == 0 {
            return None;
        }
        if examined.insert(nic) {
            if examined.len() > 32 {
                return None;
            }
            let mut adapter = MIB_IF_ROW2 {
                InterfaceLuid: NET_LUID_LH { Value: nic.luid },
                InterfaceIndex: nic.index,
                ..Default::default()
            };
            unsafe { GetIfEntry2(&mut adapter) }.ok()?;
            // The Windows bitfield: HardwareInterface (bit 0) +
            // ConnectorPresent (bit 2), and reject its other states (filter,
            // endpoint, disconnected, unauthenticated, paused, low power).
            let physical = adapter.InterfaceAndOperStatusFlags._bitfield == 0b0000_0101;
            if physical
                && adapter.InterfaceIndex == nic.index
                && unsafe { adapter.InterfaceLuid.Value } == nic.luid
                && matches!(adapter.Type, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211)
                && adapter.TunnelType == TUNNEL_TYPE_NONE
                && adapter.OperStatus == IfOperStatusUp
                && adapter.AdminStatus == NET_IF_ADMIN_STATUS_UP
                && adapter.MediaConnectState == MediaConnectStateConnected
            {
                ordinary_nics.insert(nic);
            }
        }
        routes.push(Route {
            prefix,
            width,
            gateway,
            nic,
            local: row.Loopback.0 != 0,
        });
    }
    Some(Snapshot {
        assignments,
        routes,
        ordinary_nics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }
    fn socket(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }
    const HOST: Nic = Nic {
        index: 4,
        luid: 104,
    };
    const OTHER: Nic = Nic {
        index: 9,
        luid: 109,
    };

    fn valid_v4() -> Snapshot {
        Snapshot {
            assignments: vec![Assignment {
                address: ip("192.168.10.44"),
                width: 24,
                nic: HOST,
                usable_source: true,
            }],
            routes: vec![Route {
                prefix: ip("0.0.0.0"),
                width: 0,
                gateway: ip("192.168.10.1"),
                nic: HOST,
                local: false,
            }],
            ordinary_nics: [HOST].into_iter().collect(),
        }
    }

    #[test]
    fn public_route_requires_proved_physical_offlink_gateway_in_the_right_subnet() {
        let target = socket("43.21.15.7:443");
        assert!(authorize_using(target, |_| Some(valid_v4())));
        assert!(!authorize_using(target, |_| None));
        let mut wrong_nic = valid_v4();
        wrong_nic.ordinary_nics.clear();
        assert!(!authorize_using(target, |_| Some(wrong_nic)));
        let mut bad_subnet = valid_v4();
        bad_subnet.routes[0].gateway = ip("192.168.16.1");
        assert!(!authorize_using(target, |_| Some(bad_subnet)));
        let mut self_gateway = valid_v4();
        self_gateway.routes[0].gateway = self_gateway.assignments[0].address;
        assert!(!authorize_using(target, |_| Some(self_gateway)));
        let mut no_source = valid_v4();
        no_source.assignments[0].usable_source = false;
        assert!(!authorize_using(target, |_| Some(no_source)));
    }

    #[test]
    fn public_route_rejects_host_own_subnet_and_competing_onlink_or_virtual_routes() {
        let target = socket("43.21.15.7:443");
        let mut own = valid_v4();
        own.assignments.push(Assignment {
            address: target.ip(),
            width: 32,
            nic: OTHER,
            usable_source: false,
        });
        assert!(!authorize_using(target, |_| Some(own)));
        let mut onlink_subnet = valid_v4();
        onlink_subnet.assignments.push(Assignment {
            address: ip("43.21.15.9"),
            width: 24,
            nic: OTHER,
            usable_source: true,
        });
        assert!(!authorize_using(target, |_| Some(onlink_subnet)));
        let mut proxy = valid_v4();
        proxy.routes.push(Route {
            prefix: target.ip(),
            width: 32,
            gateway: ip("0.0.0.0"),
            nic: HOST,
            local: false,
        });
        assert!(!authorize_using(target, |_| Some(proxy)));
        let mut virtual_gateway = valid_v4();
        virtual_gateway.routes.push(Route {
            prefix: target.ip(),
            width: 32,
            gateway: ip("192.168.10.1"),
            nic: OTHER,
            local: false,
        });
        assert!(!authorize_using(target, |_| Some(virtual_gateway)));
    }

    #[test]
    fn public_route_applies_public_address_policy_before_observing_the_host() {
        for target in [
            "127.0.0.1:443",
            "169.254.1.1:80",
            "10.1.2.3:443",
            "239.1.2.3:443",
            "100.64.1.1:443",
            "192.0.2.1:443",
            "[::1]:443",
            "[::ffff:43.21.15.7]:443",
            "[fe80::2%4]:443",
            "43.21.15.7:0",
        ] {
            assert!(!authorize_using(socket(target), |_| panic!(
                "policy allowed observation for {target}"
            )));
        }
    }

    #[test]
    fn public_route_accepts_a_verified_link_local_ipv6_gateway_not_a_local_destination() {
        let target = socket("[2605:abcd::1]:443");
        let snapshot = Snapshot {
            assignments: vec![
                Assignment {
                    address: ip("2604:abcd::11"),
                    width: 64,
                    nic: HOST,
                    usable_source: true,
                },
                Assignment {
                    address: ip("fe80::44"),
                    width: 64,
                    nic: HOST,
                    usable_source: true,
                },
            ],
            routes: vec![Route {
                prefix: ip("::"),
                width: 0,
                gateway: ip("fe80::1"),
                nic: HOST,
                local: false,
            }],
            ordinary_nics: [HOST].into_iter().collect(),
        };
        assert!(authorize_using(target, |_| Some(snapshot)));
    }
}
