//! Darwin LP64 addrinfo marshalling. Resolvers return only typed numeric
//! candidates; host pointers, guest strings, and network authority never cross.

use super::{
    guest_network_trace::failure, guest_tcp::encode_sockaddr, stub_handler, GuestMemory,
    StubOutcome, StubRegistry,
};
use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use wineglass_host::net::bounded_dns::{DnsError, MAX_DNS_ADDRESSES};

const AF_UNSPEC: u32 = 0;
const AF_INET: u32 = 2;
const AF_INET6: u32 = 30;
const SOCK_STREAM: u32 = 1;
const SOCK_DGRAM: u32 = 2;
const IPPROTO_TCP: u32 = 6;
const IPPROTO_UDP: u32 = 17;

const AI_PASSIVE: u32 = 1;
const AI_CANONNAME: u32 = 2;
const AI_NUMERICHOST: u32 = 4;
const AI_ADDRCONFIG: u32 = 0x400;
const AI_NUMERICSERV: u32 = 0x1000;
const AI_SUPPORTED: u32 =
    AI_PASSIVE | AI_CANONNAME | AI_NUMERICHOST | AI_ADDRCONFIG | AI_NUMERICSERV;

const ADDRINFO_SIZE: usize = 48;
const ENTRY_SIZE: usize = ADDRINFO_SIZE + 32;
const MAX_LIVE_LISTS: usize = 32;
const MAX_NODE_BYTES: usize = 254;
const MAX_SERVICE_BYTES: usize = 16;

#[derive(Clone, Copy, Debug)]
#[repr(u64)]
enum Error {
    AddressFamily = 1,
    Again = 2,
    BadFlags = 3,
    Failure = 4,
    Family = 5,
    Memory = 6,
    NoData = 7,
    NoName = 8,
    Service = 9,
    Socktype = 10,
    System = 11,
    BadHints = 12,
    Protocol = 13,
}

impl From<DnsError> for Error {
    fn from(error: DnsError) -> Self {
        match error {
            DnsError::InvalidName | DnsError::Noname => Self::NoName,
            DnsError::Denied | DnsError::Failed => Self::Failure,
            DnsError::Temporary => Self::Again,
            DnsError::NoData => Self::NoData,
        }
    }
}

impl Error {
    fn outcome(self) -> StubOutcome {
        match self {
            Self::System => StubOutcome::ReturnWithErrno {
                value: self as u64,
                errno: 14,
            },
            _ => StubOutcome::Return(self as u64),
        }
    }
}

#[derive(Default)]
struct Hints {
    flags: u32,
    family: u32,
    socktype: u32,
    protocol: u32,
}

impl Hints {
    fn read(mem: &GuestMemory, addr: u64) -> Result<Self, Error> {
        if addr == 0 {
            return Ok(Self::default());
        }
        let bytes = mem
            .read_bytes(addr, ADDRINFO_SIZE)
            .map_err(|_| Error::System)?;
        let word = |n| u32::from_le_bytes(bytes[n..n + 4].try_into().unwrap());
        if word(16) != 0 || bytes[24..].iter().any(|&byte| byte != 0) {
            return Err(Error::BadHints);
        }
        let out = Self {
            flags: word(0),
            family: word(4),
            socktype: word(8),
            protocol: word(12),
        };
        if out.flags & !AI_SUPPORTED != 0 {
            return Err(Error::BadFlags);
        }
        if !matches!(out.family, AF_UNSPEC | AF_INET | AF_INET6) {
            return Err(Error::Family);
        }
        if !matches!(out.socktype, 0 | SOCK_STREAM | SOCK_DGRAM) {
            return Err(Error::Socktype);
        }
        if !matches!(out.protocol, 0 | IPPROTO_TCP | IPPROTO_UDP) {
            return Err(Error::Protocol);
        }
        if matches!(
            (out.socktype, out.protocol),
            (SOCK_STREAM, IPPROTO_UDP) | (SOCK_DGRAM, IPPROTO_TCP)
        ) {
            return Err(Error::BadHints);
        }
        Ok(out)
    }

    fn accepts(&self, address: SocketAddr) -> bool {
        self.family == AF_UNSPEC || self.family == family(address)
    }
}

fn family(addr: SocketAddr) -> u32 {
    if addr.is_ipv4() {
        AF_INET
    } else {
        AF_INET6
    }
}

// Returns raw ASCII, never lossy UTF-8 or an unterminated truncated prefix.
fn read_text(
    mem: &GuestMemory,
    addr: u64,
    max: usize,
    invalid: Error,
) -> Result<Option<String>, Error> {
    if addr == 0 {
        return Ok(None);
    }
    let mut text = String::new();
    for offset in 0..=max {
        let p = addr.checked_add(offset as u64).ok_or(Error::System)?;
        let byte = mem.read_u8(p).map_err(|_| Error::System)?;
        if byte == 0 {
            return Ok(Some(text));
        }
        if offset == max || !byte.is_ascii() {
            return Err(invalid);
        }
        text.push(char::from(byte));
    }
    unreachable!()
}

fn parse_service(s: Option<&str>, flags: u32) -> Result<(u16, Option<u32>), Error> {
    let Some(s) = s else { return Ok((0, None)) };
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        return s
            .parse()
            .map(|port| (port, None))
            .map_err(|_| Error::Service);
    }
    if flags & AI_NUMERICSERV != 0 {
        return Err(Error::NoName);
    }
    // Established service names without consulting a host service database.
    // Unknown names fail explicitly; this allowlist is not a DNS permission.
    match s {
        "http" => Ok((80, Some(SOCK_STREAM))),
        "https" => Ok((443, Some(SOCK_STREAM))),
        "domain" => Ok((53, None)),
        _ => Err(Error::Service),
    }
}

struct Request {
    addresses: Vec<SocketAddr>,
    transports: Vec<(u32, u32)>,
    canonical: Option<String>,
    queried_name: Option<String>,
    flags: u32,
}

impl Request {
    fn parse(
        mem: &GuestMemory,
        args: [u64; 8],
        lookup: &impl Fn(&str, u16) -> Result<Vec<SocketAddr>, DnsError>,
    ) -> Result<Self, Error> {
        let [node, service, hints, ..] = args;
        let hints = Hints::read(mem, hints)?;
        let node = read_text(mem, node, MAX_NODE_BYTES, Error::NoName)?;
        let service = read_text(mem, service, MAX_SERVICE_BYTES, Error::Service)?;
        if node.is_none() && service.is_none() {
            return Err(Error::NoName);
        }
        let (port, service_socktype) = parse_service(service.as_deref(), hints.flags)?;
        let transports: Vec<_> = [(SOCK_STREAM, IPPROTO_TCP), (SOCK_DGRAM, IPPROTO_UDP)]
            .into_iter()
            .filter(|&(ty, proto)| {
                (hints.socktype == 0 || hints.socktype == ty)
                    && (hints.protocol == 0 || hints.protocol == proto)
                    && service_socktype.is_none_or(|value| value == ty)
            })
            .collect();
        if transports.is_empty() {
            return Err(Error::Service);
        }

        let mut queried_dns = false;
        let (candidate_addresses, canonical) = match node.as_deref() {
            None => {
                if hints.flags & AI_ADDRCONFIG != 0 {
                    return Err(Error::BadFlags);
                }
                let passive = hints.flags & AI_PASSIVE != 0;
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
                // Inert metadata: constructing wildcard/loopback sockaddr
                // records cannot grant permission to bind/connect or do DNS.
                (
                    vec![
                        SocketAddr::new(v6.into(), port),
                        SocketAddr::new(v4.into(), port),
                    ],
                    None,
                )
            }
            Some(name) => {
                if let Ok(ip) = name.parse::<IpAddr>() {
                    if hints.flags & AI_ADDRCONFIG != 0 {
                        return Err(Error::BadFlags);
                    }
                    let canonical = (hints.flags & AI_CANONNAME != 0).then(|| ip.to_string());
                    (vec![SocketAddr::new(ip, port)], canonical)
                } else {
                    if hints.flags & AI_NUMERICHOST != 0 {
                        return Err(Error::NoName);
                    }
                    // std's OS resolver does not expose a canonical DNS name.
                    // Do not return input text as if it were the CNAME result.
                    if hints.flags & AI_CANONNAME != 0 {
                        return Err(Error::BadFlags);
                    }
                    // Public lookup already filters for a configured, usable
                    // egress route, also meeting the named AI_ADDRCONFIG case.
                    queried_dns = true;
                    (lookup(name, port)?, None)
                }
            }
        };
        let mut addresses = Vec::new();
        for addr in candidate_addresses.into_iter().take(MAX_DNS_ADDRESSES) {
            if addr.port() == port && hints.accepts(addr) && !addresses.contains(&addr) {
                addresses.push(addr);
            }
        }
        if addresses.is_empty() {
            return Err(Error::AddressFamily);
        }
        Ok(Self {
            addresses,
            transports,
            canonical,
            queried_name: if queried_dns { node } else { None },
            flags: hints.flags,
        })
    }
}

#[derive(Default)]
struct LiveLists(BTreeSet<u64>);

impl LiveLists {
    fn publish(&mut self, mem: &mut GuestMemory, request: &Request, out: u64) -> Result<(), Error> {
        if self.0.len() >= MAX_LIVE_LISTS {
            return Err(Error::Memory);
        }
        let rows = request.addresses.len() * request.transports.len();
        let data_len =
            ENTRY_SIZE * rows + request.canonical.as_ref().map_or(0, |name| name.len() + 1);
        let head = mem.allocate_scratch(data_len as u64).ok_or(Error::Memory)?;
        let mut bytes = vec![0; data_len];
        let put32 = |buf: &mut [u8], offset, value: u32| {
            buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        };
        let put64 = |buf: &mut [u8], offset, value: u64| {
            buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        };
        let mut row = 0;
        for &address in &request.addresses {
            let (sockaddr, len) = encode_sockaddr(address);
            for &(socktype, protocol) in &request.transports {
                let base = row * ENTRY_SIZE;
                put32(&mut bytes, base, request.flags);
                put32(&mut bytes, base + 4, family(address));
                put32(&mut bytes, base + 8, socktype);
                put32(&mut bytes, base + 12, protocol);
                put32(&mut bytes, base + 16, len as u32);
                put64(&mut bytes, base + 32, head + (base + ADDRINFO_SIZE) as u64);
                if row + 1 < rows {
                    put64(&mut bytes, base + 40, head + (base + ENTRY_SIZE) as u64);
                }
                bytes[base + ADDRINFO_SIZE..base + ADDRINFO_SIZE + len]
                    .copy_from_slice(&sockaddr[..len]);
                row += 1;
            }
        }
        if let Some(canonical) = &request.canonical {
            let start = rows * ENTRY_SIZE;
            put64(&mut bytes, 24, head + start as u64);
            bytes[start..start + canonical.len()].copy_from_slice(canonical.as_bytes());
        }
        if mem.write_bytes(head, &bytes).is_err() || mem.write_u64(out, head).is_err() {
            mem.release_scratch(head);
            return Err(Error::System);
        }
        self.0.insert(head);
        Ok(())
    }
}

pub(super) fn install(
    registry: &mut StubRegistry,
    lookup: impl Fn(&str, u16) -> Result<Vec<SocketAddr>, DnsError> + Send + Sync + 'static,
    on_publish: impl Fn(&str, SocketAddr) + Send + Sync + 'static,
) {
    let lists = Arc::new(Mutex::new(LiveLists::default()));
    let results = lists.clone();
    registry.register(
        "getaddrinfo",
        stub_handler(move |a, mem, _| {
            let out = a.args[3];
            if out == 0 || !mem.is_mapped(out, 8) {
                return Error::System.outcome();
            }
            // Validate the out pointer and budget before issuing a DNS query.
            if mem.write_u64(out, 0).is_err() {
                return Error::System.outcome();
            }
            if results.lock().unwrap().0.len() >= MAX_LIVE_LISTS {
                failure(|| "getaddrinfo refused: live result budget exhausted".to_string());
                return Error::Memory.outcome();
            }
            let request = match Request::parse(mem, a.args, &lookup) {
                Ok(request) => request,
                Err(error) => {
                    let eai = error as u64;
                    failure(|| format!("getaddrinfo failed eai={eai}"));
                    return error.outcome();
                }
            };
            let published = results.lock().unwrap().publish(mem, &request, out);
            if let Err(error) = published {
                return error.outcome();
            }
            if let Some(name) = request
                .queried_name
                .as_deref()
                .filter(|_| request.transports.contains(&(SOCK_STREAM, IPPROTO_TCP)))
            {
                for &endpoint in &request.addresses {
                    if endpoint.port() != 0 {
                        on_publish(name, endpoint);
                    }
                }
            }
            StubOutcome::Return(0)
        }),
    );
    registry.register(
        "freeaddrinfo",
        stub_handler(move |a, mem, _| {
            if lists.lock().unwrap().0.remove(&a.args[0]) {
                // Free only the allocation we own; never dereference guest ai_next.
                mem.release_scratch(a.args[0]);
            }
            StubOutcome::Return(0)
        }),
    );
}
