//! Local OS routing observations. Never sends packets or performs DNS.
use std::net::IpAddr;

/// Does this network namespace have a route through an operational interface?
/// An unspecified address queries the default route for that address family.
/// This does not guarantee delivery, Internet access, or a responding server.
pub fn has_route(address: IpAddr) -> Option<bool> {
    #[cfg(windows)]
    {
        windows_route(address)
    }
    #[cfg(target_os = "android")]
    {
        android_route(address)
    }
    #[cfg(all(not(windows), not(target_os = "android")))]
    {
        let _ = address;
        None
    }
}

/// Android offers no portable route-table query, so let the kernel pick a
/// source address for a probe destination. `connect` on a UDP socket sends
/// nothing; it only fails when this namespace has no route to the address.
#[cfg(target_os = "android")]
fn android_route(address: IpAddr) -> Option<bool> {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
    // TEST-NET-1 and the IPv6 documentation prefix: never a real service, and
    // no packet leaves the socket during a connect either way.
    let (probe, bind): (SocketAddr, SocketAddr) = match address {
        IpAddr::V4(v4) => (
            SocketAddr::new(
                if v4.is_unspecified() {
                    IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1))
                } else {
                    address
                },
                9,
            ),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        ),
        IpAddr::V6(v6) => (
            SocketAddr::new(
                if v6.is_unspecified() {
                    "2001:db8::1".parse::<IpAddr>().ok()?
                } else {
                    address
                },
                9,
            ),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        ),
    };
    let socket = UdpSocket::bind(bind).ok()?;
    Some(socket.connect(probe).is_ok())
}

#[cfg(any(windows, test))]
fn prefix_matches(address: IpAddr, prefix: IpAddr, length: u8) -> bool {
    if address.is_unspecified() {
        return length == 0 && address == prefix;
    }
    match (address, prefix, length) {
        (IpAddr::V4(_), IpAddr::V4(_), 0) | (IpAddr::V6(_), IpAddr::V6(_), 0) => true,
        (IpAddr::V4(a), IpAddr::V4(p), 1..=32) => {
            (u32::from(a) ^ u32::from(p)) >> (32 - length) == 0
        }
        (IpAddr::V6(a), IpAddr::V6(p), 1..=128) => {
            (u128::from(a) ^ u128::from(p)) >> (128 - length) == 0
        }
        _ => false,
    }
}

#[cfg(windows)]
fn windows_route(address: IpAddr) -> Option<bool> {
    use std::{
        collections::HashMap,
        net::{Ipv4Addr, Ipv6Addr},
        ptr,
    };
    use windows::Win32::{
        NetworkManagement::{
            IpHelper::{
                FreeMibTable, GetIfEntry2, GetIpForwardTable2, MIB_IF_ROW2, MIB_IPFORWARD_TABLE2,
            },
            Ndis::IfOperStatusUp,
        },
        Networking::WinSock::{AF_INET, AF_INET6},
    };

    let family = if address.is_ipv4() { AF_INET } else { AF_INET6 };
    let mut raw = ptr::null_mut();
    // Windows allocates the documented flexible route table on success.
    unsafe { GetIpForwardTable2(family, &mut raw) }.ok()?;
    let table = Table(std::ptr::NonNull::new(raw)?);
    struct Table(std::ptr::NonNull<MIB_IPFORWARD_TABLE2>);
    impl Drop for Table {
        fn drop(&mut self) {
            // The pointer is non-null and owned by this guard.
            let _ = unsafe { FreeMibTable(self.0.as_ptr().cast()) };
        }
    }

    // NumEntries and Table describe the array allocated by IP Helper, which
    // remains alive until the guard drops and is never mutated by Wineglass.
    let count = unsafe { (*table.0.as_ptr()).NumEntries } as usize;
    if count > 32768 {
        return None;
    }
    let base = unsafe {
        ptr::addr_of!((*table.0.as_ptr()).Table)
            .cast::<windows::Win32::NetworkManagement::IpHelper::MIB_IPFORWARD_ROW2>()
    };
    let mut status_by_if = HashMap::new();
    let mut uncertain = false;
    for i in 0..count {
        let row = unsafe { &*base.add(i) };
        if row.ValidLifetime == 0 || (address.is_unspecified() && row.Loopback.0 != 0) {
            continue;
        }
        let prefix = row.DestinationPrefix.Prefix;
        // The socket-address family is the union discriminator of these
        // operating-system-provided rows. Address bytes are in network order.
        let prefix = unsafe {
            match prefix.si_family {
                AF_INET => IpAddr::V4(Ipv4Addr::from(
                    prefix.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes(),
                )),
                AF_INET6 => IpAddr::V6(Ipv6Addr::from(prefix.Ipv6.sin6_addr.u.Byte)),
                _ => continue,
            }
        };
        if !prefix_matches(address, prefix, row.DestinationPrefix.PrefixLength) {
            continue;
        }
        let up = status_by_if.entry(row.InterfaceIndex).or_insert_with(|| {
            let mut nic = MIB_IF_ROW2 {
                InterfaceIndex: row.InterfaceIndex,
                ..Default::default()
            };
            // Same host query plane, using only the kernel-reported if-index.
            unsafe { GetIfEntry2(&mut nic) }
                .ok()
                .map(|_| nic.OperStatus == IfOperStatusUp)
        });
        match up {
            Some(true) => return Some(true),
            None => uncertain = true,
            Some(false) => {}
        }
    }
    (!uncertain).then_some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_subnet_and_default_routes_hold_the_correct_address_families() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(prefix_matches(ip("192.0.2.21"), ip("192.0.2.0"), 24));
        assert!(!prefix_matches(ip("192.0.3.21"), ip("192.0.2.0"), 24));
        assert!(prefix_matches(
            ip("2001:db8:14::42"),
            ip("2001:db8:14::"),
            48
        ));
        assert!(!prefix_matches(ip("2001:db9::1"), ip("2001:db8::"), 32));
        assert!(prefix_matches(ip("0.0.0.0"), ip("0.0.0.0"), 0));
        assert!(!prefix_matches(ip("0.0.0.0"), ip("0.0.0.0"), 32));
        assert!(!prefix_matches(ip("::"), ip("0.0.0.0"), 0));
        assert!(prefix_matches(ip("2001:db8::1"), ip("::"), 0));
    }

    #[cfg(windows)]
    #[test]
    fn windows_ip_helper_observes_loopback_without_sending_packets() {
        assert_eq!(has_route("127.0.0.1".parse().unwrap()), Some(true));
    }
}
