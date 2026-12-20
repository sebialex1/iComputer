//! Per-invocation permission for mediated guest network access.
//! An approved rule covers one DNS name and port (default 443). All public
//! hosts instead admits eligible names on a guest-requested nonzero port.
//! Neither mode performs prefetch, permits an unleased numeric TCP dial,
//! or changes public-route, HTTPS, and certificate checks.
use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::Mutex,
    time::{Duration, Instant},
};

const OPTION: &str = "--allow-public-host=";
const ALL_PUBLIC_OPTION: &str = "--allow-all-public-hosts";
const MAX_HOST_RULES: usize = 32;
const MAX_ENDPOINTS: usize = 128;
const ENDPOINT_LEASE: Duration = Duration::from_secs(60);

#[derive(Debug)]
enum HostAccess {
    Approved(HashSet<(String, u16)>),
    AllPublic,
}

#[derive(Debug)]
pub struct PublicNetwork {
    hosts: HostAccess,
    // Numeric permits do not assert which hostname an opaque TCP stream will
    // use on a shared IP. The caller must independently verify the host route
    // immediately before dialing; HTTPS additionally verifies the hostname.
    endpoints: Mutex<HashMap<SocketAddr, Instant>>,
}

impl PublicNetwork {
    pub fn from_args(
        args: &[String],
        offline: bool,
        headless: bool,
    ) -> Result<Option<Self>, &'static str> {
        if args.iter().any(|arg| arg == "--allow-public-host") {
            return Err("use --allow-public-host=HOST or --allow-public-host=HOST:PORT");
        }
        let all_flags = args
            .iter()
            .filter(|arg| arg.as_str() == ALL_PUBLIC_OPTION)
            .count();
        if all_flags > 1
            || args.iter().any(|arg| {
                arg.strip_prefix(ALL_PUBLIC_OPTION)
                    .is_some_and(|tail| tail.starts_with('='))
            })
        {
            return Err("use --allow-all-public-hosts once without a value");
        }
        let mut rules = args
            .iter()
            .filter_map(|arg| arg.strip_prefix(OPTION))
            .peekable();
        let approved = rules.peek().is_some();
        let all_public = all_flags == 1;
        if !approved && !all_public {
            return Ok(None);
        }
        if offline || headless || args.iter().any(|arg| arg == "--allow-local-network") {
            return Err("public network requests cannot be combined with offline, headless, or local-network mode");
        }
        if approved && all_public {
            return Err("choose either approved public hosts or all public hosts, not both");
        }
        if all_public {
            return Ok(Some(Self::new(HostAccess::AllPublic)));
        }
        let mut host_rules = HashSet::new();
        for (index, rule) in rules.enumerate() {
            if index >= MAX_HOST_RULES {
                return Err("too many public network host rules");
            }
            let (host, port) = match rule.split_once(':') {
                Some((host, digits))
                    if !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()) =>
                {
                    let port = digits
                        .parse::<u16>()
                        .ok()
                        .filter(|&p| p != 0)
                        .ok_or("invalid public network port")?;
                    (host, port)
                }
                Some(_) => return Err("invalid public network port"),
                None => (rule, 443),
            };
            let canonical = canonical_host(host).ok_or("invalid public network hostname")?;
            host_rules.insert((canonical, port));
        }
        Ok(Some(Self::new(HostAccess::Approved(host_rules))))
    }

    /// Public internet access for a whole app session, the way a phone app
    /// expects it: eligible public names on a guest-chosen port, still subject
    /// to the resolver and public-route checks.
    pub fn all_public() -> Self {
        Self::new(HostAccess::AllPublic)
    }

    fn new(hosts: HostAccess) -> Self {
        Self {
            hosts,
            endpoints: Mutex::new(HashMap::new()),
        }
    }

    pub fn allows_host(&self, host: &str, port: u16) -> bool {
        let Some(host) = canonical_host(host) else {
            return false;
        };
        match &self.hosts {
            HostAccess::Approved(rules) => rules.contains(&(host, port)),
            HostAccess::AllPublic => {
                let tld = host.rsplit('.').next().unwrap();
                // Match the resolver's additional local namespaces before
                // either transport can resolve them. Treat legacy hexadecimal
                // IPv4 spellings like other numeric literals, not DNS names.
                port != 0
                    && !matches!(tld, "home" | "corp" | "localdomain")
                    && !tld
                        .strip_prefix("0x")
                        .is_some_and(|tail| tail.bytes().all(|b| b.is_ascii_hexdigit()))
            }
        }
    }

    pub fn remember_at(&self, host: &str, endpoint: SocketAddr, now: Instant) {
        if !self.allows_host(host, endpoint.port())
            || super::TcpAccess::PublicOnly
                .check_target(endpoint)
                .is_err()
        {
            return;
        }
        let Ok(mut endpoints) = self.endpoints.lock() else {
            return;
        };
        endpoints.retain(|_, recorded| still_valid(*recorded, now));
        if endpoints.len() < MAX_ENDPOINTS || endpoints.contains_key(&endpoint) {
            endpoints.insert(endpoint, now);
        }
    }

    pub fn permits_at(&self, endpoint: SocketAddr, now: Instant) -> bool {
        self.endpoints
            .lock()
            .ok()
            .and_then(|endpoints| endpoints.get(&endpoint).copied())
            .is_some_and(|recorded| still_valid(recorded, now))
    }
}

fn still_valid(recorded: Instant, now: Instant) -> bool {
    now.checked_duration_since(recorded)
        .is_some_and(|age| age < ENDPOINT_LEASE)
}

fn canonical_host(raw: &str) -> Option<String> {
    let host = raw.strip_suffix('.').unwrap_or(raw);
    if host.len() > 253 || !host.is_ascii() || !host.contains('.') {
        return None;
    }
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        {
            return None;
        }
    }
    let lower = host.to_ascii_lowercase();
    let tld = lower.rsplit('.').next()?;
    if !tld.bytes().any(|c| c.is_ascii_alphabetic())
        || matches!(
            tld,
            "arpa"
                | "example"
                | "internal"
                | "invalid"
                | "lan"
                | "local"
                | "localhost"
                | "onion"
                | "test"
        )
    {
        return None;
    }
    Some(lower)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).into()).collect()
    }
    #[test]
    fn only_explicit_interactive_network_can_enable_a_policy() {
        assert!(
            PublicNetwork::from_args(&args(&["fixture.ipa"]), false, false)
                .unwrap()
                .is_none()
        );
        let enabled = args(&["fixture.ipa", "--allow-public-host=example.com"]);
        assert!(PublicNetwork::from_args(&enabled, true, false).is_err());
        assert!(PublicNetwork::from_args(&enabled, false, true).is_err());
        assert!(PublicNetwork::from_args(
            &args(&["--allow-local-network", "--allow-public-host=example.com"]),
            false,
            false
        )
        .is_err());
        assert!(PublicNetwork::from_args(&enabled, false, false)
            .unwrap()
            .is_some());
    }
    #[test]
    fn host_rules_are_exact_normalized_and_port_scoped() {
        let p = PublicNetwork::from_args(
            &args(&[
                "--allow-public-host=ExAmPle.COM.",
                "--allow-public-host=another.com:8443",
            ]),
            false,
            false,
        )
        .unwrap()
        .unwrap();
        assert!(p.allows_host("example.com", 443));
        assert!(p.allows_host("EXAMPLE.COM.", 443));
        assert!(p.allows_host("another.com", 8443));
        assert!(!p.allows_host("example.com", 80));
        assert!(!p.allows_host("sub.example.com", 443));
        assert!(!p.allows_host("example.com.attacker.net", 443));
        for bad in [
            "127.0.0.1",
            "*.example.com",
            "https://example.com",
            "foo.local",
            "example.com:0",
            "a..com",
            "example.com:443/foo",
            "example.com..",
            "metadata.google.internal",
            "localhost.example",
            "foo.123",
            "",
        ] {
            let rule = format!("--allow-public-host={bad}");
            assert!(
                PublicNetwork::from_args(&[rule], false, false).is_err(),
                "{bad}"
            );
        }
    }
    #[test]
    fn only_known_addresses_are_permitted_temporarily_on_their_exact_port() {
        let p = PublicNetwork::from_args(&args(&["--allow-public-host=example.com"]), false, false)
            .unwrap()
            .unwrap();
        let other =
            PublicNetwork::from_args(&args(&["--allow-public-host=example.com"]), false, false)
                .unwrap()
                .unwrap();
        let now = Instant::now();
        let endpoint = "93.184.216.34:443".parse().unwrap();
        let wrong_port = "93.184.216.34:444".parse().unwrap();
        assert!(!p.permits_at(endpoint, now));
        p.remember_at("elsewhere.com", endpoint, now);
        p.remember_at("example.com", wrong_port, now);
        assert!(!p.permits_at(endpoint, now));
        assert!(!p.permits_at(wrong_port, now));
        p.remember_at("example.com", endpoint, now);
        assert!(p.permits_at(endpoint, now + Duration::from_secs(30)));
        assert!(!other.permits_at(endpoint, now));
        assert!(!p.permits_at(endpoint, now + Duration::from_secs(61)));
    }
    #[test]
    fn all_public_is_an_exact_explicit_interactive_option() {
        let all = args(&["fixture.ipa", "--allow-all-public-hosts"]);
        assert!(PublicNetwork::from_args(&all, false, false)
            .unwrap()
            .is_some());
        assert!(PublicNetwork::from_args(&all, true, false).is_err());
        assert!(PublicNetwork::from_args(&all, false, true).is_err());
        for command in [
            args(&["--allow-all-public-hosts", "--allow-local-network"]),
            args(&[
                "--allow-all-public-hosts",
                "--allow-public-host=example.com",
            ]),
            args(&["--allow-all-public-hosts", "--allow-public-host"]),
            args(&["--allow-all-public-hosts", "--allow-all-public-hosts"]),
            args(&["--allow-all-public-hosts=1"]),
        ] {
            assert!(PublicNetwork::from_args(&command, false, false).is_err());
        }
        assert!(
            PublicNetwork::from_args(&args(&["fixture.ipa"]), false, true)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn all_public_broadens_names_not_literals_private_dns_or_lease_scope() {
        let p = PublicNetwork::from_args(&args(&["--allow-all-public-hosts"]), false, false)
            .unwrap()
            .unwrap();
        assert!(p.allows_host("AppServer.Example.COM.", 443));
        assert!(p.allows_host("another.example.com", 8443));
        assert!(!p.allows_host("another.example.com", 0));
        for denied in [
            "localhost",
            "files.home",
            "corp-net.corp",
            "dns.localdomain",
            "printer.local",
            "router.lan",
            "x.internal",
            "x.test",
            "x.home.arpa",
            "x.onion",
            "93.184.216.34",
            "2606:4700::1",
            "0x7f.0x0.0x0.0x1",
            "1.2.3.0x",
            "selective.*.example.com",
            "https://example.com",
            "",
        ] {
            assert!(!p.allows_host(denied, 443), "{denied}");
        }

        // All of these addresses and requests are synthetic policy input. No
        // host resolver, socket, TLS, or Windows route probe runs in this test.
        let now = Instant::now();
        let endpoint = "93.184.216.34:443".parse().unwrap();
        let other_port = "93.184.216.34:8443".parse().unwrap();
        assert!(!p.permits_at(endpoint, now));
        p.remember_at("93.184.216.34", endpoint, now);
        assert!(!p.permits_at(endpoint, now));
        p.remember_at("a.example.com", endpoint, now);
        assert!(p.permits_at(endpoint, now + Duration::from_secs(30)));
        assert!(!p.permits_at(other_port, now));
        assert!(!p.permits_at(endpoint, now + Duration::from_secs(60)));
        for denied_endpoint in [
            "127.0.0.1:443",
            "169.254.169.254:443",
            "10.0.0.1:443",
            "224.0.0.1:443",
            "192.0.2.1:443",
            "[fc00::1]:443",
            "[::ffff:10.0.0.1]:443",
            "[fe80::1%1]:443",
            "93.184.216.34:0",
        ] {
            let addr = denied_endpoint.parse().unwrap();
            p.remember_at("a.example.com", addr, now);
            assert!(!p.permits_at(addr, now), "{denied_endpoint}");
        }
    }

    #[test]
    fn all_public_retains_bounded_per_launch_exact_port_leases() {
        let command = args(&["--allow-all-public-hosts"]);
        let p = PublicNetwork::from_args(&command, false, false)
            .unwrap()
            .unwrap();
        let other = PublicNetwork::from_args(&command, false, false)
            .unwrap()
            .unwrap();
        let now = Instant::now();
        let endpoint = |port: u16| SocketAddr::from(([93, 184, 216, 34], port));
        for i in 0..128 {
            p.remember_at("a.example.com", endpoint(3000 + i), now);
        }
        assert!(p.permits_at(endpoint(3127), now));
        p.remember_at("a.example.com", endpoint(3128), now);
        assert!(!p.permits_at(endpoint(3128), now));
        assert!(!other.permits_at(endpoint(3000), now));
        let expired = now + Duration::from_secs(60);
        p.remember_at("b.example.com", endpoint(3128), expired);
        assert!(p.permits_at(endpoint(3128), expired));
    }
}
