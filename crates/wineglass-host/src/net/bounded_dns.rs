//! Time- and concurrency-bounded OS DNS behind launcher-owned policy.
//! DNS never dials a returned candidate. Each connection must enforce its own
//! address and route policy again at the actual numeric destination.

use super::TcpAccess;
use std::{
    io,
    net::{SocketAddr, ToSocketAddrs},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};

pub const MAX_DNS_ADDRESSES: usize = 16;
const MAX_SCANNED_ADDRESSES: usize = 64;
const MAX_IN_FLIGHT: usize = 4;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsError {
    InvalidName,
    Denied,
    Temporary,
    Noname,
    NoData,
    Failed,
}

type NameCheck = dyn Fn(&str, u16) -> bool + Send + Sync;
type RouteCheck = dyn Fn(SocketAddr) -> bool + Send + Sync;
type Lookup = dyn Fn(&str, u16) -> Result<Vec<SocketAddr>, DnsError> + Send + Sync;

struct Gate {
    name_check: Box<NameCheck>,
    route_check: Box<RouteCheck>,
    lookup: Box<Lookup>,
    active: Arc<AtomicUsize>,
    wait: Duration,
}

/// A capability object installed by the launcher before executing guest code.
/// Default construction cannot use the host resolver.
#[derive(Clone, Default)]
pub struct BoundedDns(Option<Arc<Gate>>);

impl BoundedDns {
    pub fn offline() -> Self {
        Self::default()
    }

    /// Requires both a trusted, pre-lookup name/port allow policy and a
    /// trusted local route check. Neither closure can come from guest code.
    /// The name policy receives a normalized ASCII name without a trailing
    /// dot; port zero means only address metadata was requested.
    pub fn public_only(
        name_check: impl Fn(&str, u16) -> bool + Send + Sync + 'static,
        route_check: impl Fn(SocketAddr) -> bool + Send + Sync + 'static,
    ) -> Self {
        Self::with_lookup(name_check, route_check, os_lookup, LOOKUP_TIMEOUT)
    }

    fn with_lookup(
        name_check: impl Fn(&str, u16) -> bool + Send + Sync + 'static,
        route_check: impl Fn(SocketAddr) -> bool + Send + Sync + 'static,
        lookup: impl Fn(&str, u16) -> Result<Vec<SocketAddr>, DnsError> + Send + Sync + 'static,
        wait: Duration,
    ) -> Self {
        Self(Some(Arc::new(Gate {
            name_check: Box::new(name_check),
            route_check: Box::new(route_check),
            lookup: Box::new(lookup),
            active: Arc::new(AtomicUsize::new(0)),
            wait,
        })))
    }

    pub fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, DnsError> {
        let gate = self.0.as_ref().ok_or(DnsError::Denied)?;
        let name = normalized_host(host)?;
        if !(gate.name_check)(&name, port) {
            return Err(DnsError::Denied);
        }
        let permit = Permit::acquire(&gate.active)?;
        let wait = gate.wait;
        let gate = gate.clone();
        let (sender, receiver) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("wineglass-dns".into())
            .spawn(move || {
                // Absolute name only: don't let the platform append any
                // private host/VPN search suffix to a guest-supplied label.
                let qualified = format!("{name}.");
                let result = (gate.lookup)(&qualified, port).and_then(|values| {
                    let mut allowed = Vec::new();
                    for value in values.into_iter().take(MAX_SCANNED_ADDRESSES) {
                        if value.port() != port || allowed.contains(&value) {
                            continue;
                        }
                        let mut route_target = value;
                        if port == 0 {
                            // Only to inspect the IP route, never to dial or
                            // add a service port to returned metadata.
                            route_target.set_port(1);
                        }
                        if TcpAccess::PublicOnly.check_target(route_target).is_ok()
                            && (gate.route_check)(route_target)
                        {
                            allowed.push(value);
                            if allowed.len() == MAX_DNS_ADDRESSES {
                                break;
                            }
                        }
                    }
                    if allowed.is_empty() {
                        Err(DnsError::NoData)
                    } else {
                        Ok(allowed)
                    }
                });
                drop(permit);
                let _ = sender.send(result);
            })
            .map_err(|_| DnsError::Temporary)?;
        // std's OS lookup has no portable cancellation API. A timed-out job
        // retains its permit until it actually returns, never piling up.
        receiver.recv_timeout(wait).map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => DnsError::Temporary,
            mpsc::RecvTimeoutError::Disconnected => DnsError::Failed,
        })?
    }
}

struct Permit(Arc<AtomicUsize>);

impl Permit {
    fn acquire(active: &Arc<AtomicUsize>) -> Result<Self, DnsError> {
        let mut current = active.load(Ordering::Acquire);
        loop {
            if current >= MAX_IN_FLIGHT {
                return Err(DnsError::Temporary);
            }
            match active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(Self(active.clone())),
                Err(observed) => current = observed,
            }
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn normalized_host(host: &str) -> Result<String, DnsError> {
    let host = host.strip_suffix('.').unwrap_or(host);
    if !host.is_ascii() || host.len() > 253 {
        return Err(DnsError::InvalidName);
    }
    let (_, last) = host.rsplit_once('.').ok_or(DnsError::InvalidName)?;
    // Reject legacy numeric-address spellings; only the separate numeric parser
    // may accept addresses, without asking the DNS/NSS/search machinery.
    if !last.bytes().any(|b| b.is_ascii_alphabetic()) {
        return Err(DnsError::InvalidName);
    }
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(DnsError::InvalidName);
        }
    }
    let host = host.to_ascii_lowercase();
    let last = host.rsplit('.').next().unwrap();
    // Disallow special-use, multicast, reverse lookup, and typical local
    // namespaces before any query, even if a permissive name ACL is supplied.
    if matches!(
        last,
        "local"
            | "localhost"
            | "localdomain"
            | "lan"
            | "home"
            | "corp"
            | "internal"
            | "arpa"
            | "onion"
            | "invalid"
            | "test"
            | "example"
    ) {
        return Err(DnsError::Denied);
    }
    Ok(host)
}

fn os_lookup(qualified: &str, port: u16) -> Result<Vec<SocketAddr>, DnsError> {
    let addresses =
        (qualified, port)
            .to_socket_addrs()
            .map_err(|e| match (e.kind(), e.raw_os_error()) {
                (io::ErrorKind::NotFound, _) | (_, Some(11001)) => DnsError::Noname,
                (
                    io::ErrorKind::TimedOut
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::Interrupted,
                    _,
                )
                | (_, Some(11002)) => DnsError::Temporary,
                (_, Some(11004)) => DnsError::NoData,
                _ => DnsError::Failed,
            })?;
    Ok(addresses.take(MAX_SCANNED_ADDRESSES).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn bounded_dns_applies_policy_before_queries_and_checks_every_candidate() {
        let queries = Arc::new(Mutex::new(Vec::new()));
        let seen = queries.clone();
        let resolver = BoundedDns::with_lookup(
            |name, port| name == "approved.example.com" && port == 443,
            |endpoint| endpoint.ip() != "1.1.1.1".parse::<std::net::IpAddr>().unwrap(),
            move |name, port| {
                seen.lock().unwrap().push((name.to_owned(), port));
                Ok([
                    "127.0.0.1:443",
                    "192.168.10.5:443",
                    "[::ffff:8.8.8.8]:443",
                    "1.1.1.1:443",
                    "8.8.8.8:443",
                    "8.8.8.8:443",
                    "9.9.9.9:444",
                ]
                .into_iter()
                .map(|s| s.parse().unwrap())
                .collect())
            },
            LOOKUP_TIMEOUT,
        );
        assert_eq!(
            BoundedDns::offline().resolve("approved.example.com", 443),
            Err(DnsError::Denied)
        );
        for name in [
            "localhost",
            "box",
            "example.com..",
            "192.168.0.1",
            "0177.0.0.1",
            "a_b.com",
            "x.local",
            "a.home.arpa",
            "unapproved.example.com",
        ] {
            assert!(resolver.resolve(name, 443).is_err(), "{name}");
        }
        assert_eq!(
            resolver.resolve("approved.example.com", 80),
            Err(DnsError::Denied)
        );
        assert!(queries.lock().unwrap().is_empty());
        assert_eq!(
            resolver.resolve("APPROVED.Example.Com.", 443),
            Ok(vec!["8.8.8.8:443".parse().unwrap()])
        );
        assert_eq!(
            *queries.lock().unwrap(),
            [("approved.example.com.".into(), 443)]
        );
    }

    #[test]
    fn bounded_dns_returns_only_a_finite_number_of_distinct_candidates() {
        let resolver = BoundedDns::with_lookup(
            |_, port| port == 0,
            |endpoint| endpoint.port() == 1,
            |_, port| {
                Ok((1..100)
                    .map(|d| SocketAddr::from(([8, 8, 8, d], port)))
                    .collect())
            },
            LOOKUP_TIMEOUT,
        );
        let answers = resolver.resolve("metadata.example.com", 0).unwrap();
        assert_eq!(answers.len(), MAX_DNS_ADDRESSES);
        assert!(answers.iter().all(|entry| entry.port() == 0));
    }

    #[test]
    fn bounded_dns_timed_out_jobs_retain_permits_until_they_really_finish() {
        use std::sync::{Condvar, Mutex};
        let wait_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let job_wait = wait_gate.clone();
        let resolver = BoundedDns::with_lookup(
            |_, _| true,
            |_| true,
            move |_, _| {
                let (lock, cv) = &*job_wait;
                let _guard = cv.wait_while(lock.lock().unwrap(), |done| !*done).unwrap();
                Ok(vec![])
            },
            Duration::from_millis(5),
        );
        for _ in 0..MAX_IN_FLIGHT {
            assert_eq!(
                resolver.resolve("slow.example.com", 443),
                Err(DnsError::Temporary)
            );
        }
        let active = &resolver.0.as_ref().unwrap().active;
        assert_eq!(active.load(Ordering::Acquire), MAX_IN_FLIGHT);
        assert_eq!(
            resolver.resolve("slow.example.com", 443),
            Err(DnsError::Temporary)
        );
        assert_eq!(active.load(Ordering::Acquire), MAX_IN_FLIGHT);
        let (lock, cv) = &*wait_gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while active.load(Ordering::Acquire) != 0 && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(active.load(Ordering::Acquire), 0);
    }
}
