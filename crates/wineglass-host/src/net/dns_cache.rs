//! TTL cache for bounded guest DNS lookups.
//!
//! [`BoundedDns`] resolves through the OS on every call: a worker thread, a
//! resolver round trip, a name policy check and a route check per candidate.
//! Guest HTTP clients re-resolve the same names for every request, so repeats
//! pay that cost each time. [`DnsCache`] remembers the bounded resolver's
//! already policy-filtered answers for a short TTL and serves repeats from
//! memory.
//!
//! The cache inherits the resolver's safety properties and adds none of its own
//! trust: it only ever stores answers that the name and route checks already
//! accepted, so a hit cannot widen policy. Callers still revalidate the numeric
//! destination at connect time (`TcpAccess::check_target`), which is what makes
//! caching safe at all — a stale or re-pointed record cannot reach a blocked
//! network because the dial itself is checked again.
//!
//! Deliberate limits:
//! - Only positive answers and definitive negatives (`Noname`, `NoData`) are
//!   cached. `Denied` (policy), `Temporary` and `Failed` are never cached:
//!   policy and network state can change between two guest calls.
//! - Negative answers use a separate, short TTL.
//! - The map is capacity-bounded, so a guest cycling names cannot grow it
//!   without limit; expired entries are reclaimed before live ones are evicted.
//! - A TTL of zero disables caching for that answer class. Keep TTLs modest
//!   (tens of seconds, not hours): this is a latency aid, not a resolver.

use super::bounded_dns::{BoundedDns, DnsError};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// Default lifetime for a successful answer.
pub const DEFAULT_POSITIVE_TTL: Duration = Duration::from_secs(60);
/// Default lifetime for a definitive "no such name"/"no data" answer.
pub const DEFAULT_NEGATIVE_TTL: Duration = Duration::from_secs(5);
/// Default number of distinct `(name, port)` answers kept.
pub const DEFAULT_MAX_ENTRIES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheConfig {
    pub positive_ttl: Duration,
    pub negative_ttl: Duration,
    pub max_entries: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            positive_ttl: DEFAULT_POSITIVE_TTL,
            negative_ttl: DEFAULT_NEGATIVE_TTL,
            max_entries: DEFAULT_MAX_ENTRIES,
        }
    }
}

/// Counters for measured evidence and the host's one-line diagnostic. All
/// values are cumulative except `entries`, which is the current map size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    /// Entries found but past their TTL (counted as a miss as well).
    pub expired: u64,
    /// Live entries dropped to stay within `max_entries`.
    pub evictions: u64,
    /// Hits that returned a cached negative answer.
    pub negative_hits: u64,
    pub entries: usize,
}

type Key = (String, u16);

#[derive(Clone)]
struct Entry {
    answer: Result<Vec<SocketAddr>, DnsError>,
    inserted: Duration,
    ttl: Duration,
}

#[derive(Default)]
struct State {
    entries: HashMap<Key, Entry>,
    stats: CacheStats,
}

/// Bounded DNS answers with a per-entry TTL. Cheap to share: lookups take the
/// internal mutex only for the map operation, never across resolver I/O.
pub struct DnsCache {
    inner: Mutex<State>,
    config: CacheConfig,
    clock: Box<dyn Fn() -> Duration + Send + Sync>,
}

impl Default for DnsCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DnsCache {
    pub fn new() -> Self {
        Self::with_config(CacheConfig::default())
    }

    pub fn with_config(config: CacheConfig) -> Self {
        Self::with_clock(config, monotonic_now)
    }

    /// Test seam: the clock is injectable so TTL behaviour is pinned without
    /// sleeping. Production callers use [`DnsCache::new`]/[`DnsCache::with_config`].
    fn with_clock(
        config: CacheConfig,
        clock: impl Fn() -> Duration + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Mutex::new(State::default()),
            config,
            clock: Box::new(clock),
        }
    }

    /// Resolve `host:port`, serving a fresh cached answer when one exists and
    /// calling `lookup` (normally `BoundedDns::resolve`) otherwise. `lookup`
    /// runs outside the lock, so a slow resolver never blocks cache hits.
    pub fn resolve(
        &self,
        host: &str,
        port: u16,
        lookup: impl FnOnce(&str, u16) -> Result<Vec<SocketAddr>, DnsError>,
    ) -> Result<Vec<SocketAddr>, DnsError> {
        let key = cache_key(host, port);
        if let Lookup::Hit(answer) = self.find(&key, (self.clock)()) {
            return answer;
        }
        // Miss: hand the caller's own host spelling to the resolver so its
        // validation (trailing dot, ASCII, policy) stays authoritative.
        let answer = lookup(host, port);
        self.store(key, &answer, (self.clock)());
        answer
    }

    pub fn stats(&self) -> CacheStats {
        let state = self.lock();
        CacheStats {
            entries: state.entries.len(),
            ..state.stats
        }
    }

    /// Single line for the host log: no names or addresses, only counters, so
    /// it is safe to emit unconditionally from guest-adjacent code.
    pub fn log_line(&self) -> String {
        let stats = self.stats();
        format!(
            "dns_cache hits={} misses={} expired={} evictions={} negative_hits={} entries={}",
            stats.hits,
            stats.misses,
            stats.expired,
            stats.evictions,
            stats.negative_hits,
            stats.entries
        )
    }

    pub fn clear(&self) {
        let mut state = self.lock();
        state.entries.clear();
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A panic elsewhere must not disable DNS: recover the map and continue.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn find(&self, key: &Key, now: Duration) -> Lookup {
        let mut state = self.lock();
        let fresh = match state.entries.get(key) {
            Some(entry) if now.saturating_sub(entry.inserted) < entry.ttl => {
                Some(entry.answer.clone())
            }
            _ => None,
        };
        if let Some(answer) = fresh {
            state.stats.hits += 1;
            if answer.is_err() {
                state.stats.negative_hits += 1;
            }
            return Lookup::Hit(answer);
        }
        if state.entries.remove(key).is_some() {
            state.stats.expired += 1;
        }
        state.stats.misses += 1;
        Lookup::Miss
    }

    fn store(&self, key: Key, answer: &Result<Vec<SocketAddr>, DnsError>, now: Duration) {
        let ttl = match answer {
            Ok(_) => self.config.positive_ttl,
            // Only definitive negatives. Policy and transient failures must be
            // retried against the live state on the next call.
            Err(DnsError::Noname | DnsError::NoData) => self.config.negative_ttl,
            Err(_) => return,
        };
        if ttl.is_zero() || self.config.max_entries == 0 {
            return;
        }
        let mut state = self.lock();
        if !state.entries.contains_key(&key) && state.entries.len() >= self.config.max_entries {
            state
                .entries
                .retain(|_, entry| now.saturating_sub(entry.inserted) < entry.ttl);
            if state.entries.len() >= self.config.max_entries {
                let oldest = state
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.inserted)
                    .map(|(key, _)| key.clone());
                if let Some(oldest) = oldest {
                    state.entries.remove(&oldest);
                    state.stats.evictions += 1;
                }
            }
        }
        state.entries.insert(
            key,
            Entry {
                answer: answer.clone(),
                inserted: now,
                ttl,
            },
        );
    }
}

enum Lookup {
    Hit(Result<Vec<SocketAddr>, DnsError>),
    Miss,
}

/// Cache plus the bounded resolver it fronts: the drop-in type for host code
/// that currently calls `BoundedDns::resolve` directly.
pub struct CachedDns {
    cache: DnsCache,
    dns: BoundedDns,
}

impl CachedDns {
    pub fn new(dns: BoundedDns) -> Self {
        Self {
            cache: DnsCache::new(),
            dns,
        }
    }

    pub fn with_config(dns: BoundedDns, config: CacheConfig) -> Self {
        Self {
            cache: DnsCache::with_config(config),
            dns,
        }
    }

    pub fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, DnsError> {
        self.cache
            .resolve(host, port, |host, port| self.dns.resolve(host, port))
    }

    pub fn cache(&self) -> &DnsCache {
        &self.cache
    }
}

/// Same normalization the resolver applies: one entry per name regardless of
/// trailing dot or letter case, and one per port.
fn cache_key(host: &str, port: u16) -> Key {
    let host = host.strip_suffix('.').unwrap_or(host);
    (host.to_ascii_lowercase(), port)
}

fn monotonic_now() -> Duration {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::Arc;

    fn manual_clock() -> (
        Arc<Mutex<Duration>>,
        impl Fn() -> Duration + Send + Sync + 'static,
    ) {
        let shared = Arc::new(Mutex::new(Duration::ZERO));
        let reader = shared.clone();
        (shared, move || *reader.lock().unwrap())
    }

    fn addr() -> Vec<SocketAddr> {
        vec!["93.184.216.34:443".parse().unwrap()]
    }

    #[test]
    fn cache_is_shareable_across_guest_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DnsCache>();
        assert_send_sync::<CachedDns>();
    }

    #[test]
    fn repeated_lookups_are_served_from_cache_until_the_ttl_expires() {
        let (clock, now) = manual_clock();
        let cache = DnsCache::with_clock(
            CacheConfig {
                positive_ttl: Duration::from_secs(30),
                ..CacheConfig::default()
            },
            now,
        );
        let calls = Cell::new(0);
        let lookup = |_: &str, _: u16| {
            calls.set(calls.get() + 1);
            Ok(addr())
        };

        assert_eq!(cache.resolve("a.example.com", 443, lookup), Ok(addr()));
        assert_eq!(cache.resolve("a.example.com", 443, lookup), Ok(addr()));
        assert_eq!(calls.get(), 1, "second lookup must be a cache hit");

        *clock.lock().unwrap() = Duration::from_secs(29);
        assert_eq!(cache.resolve("a.example.com", 443, lookup), Ok(addr()));
        assert_eq!(calls.get(), 1, "still fresh just before the TTL");

        *clock.lock().unwrap() = Duration::from_secs(31);
        assert_eq!(cache.resolve("a.example.com", 443, lookup), Ok(addr()));
        assert_eq!(calls.get(), 2, "expired entry must re-resolve");

        let stats = cache.stats();
        assert_eq!((stats.hits, stats.misses, stats.expired), (2, 2, 1));
        assert_eq!(stats.entries, 1);
    }

    #[test]
    fn definitive_negatives_are_cached_briefly_but_policy_errors_are_never_cached() {
        let (clock, now) = manual_clock();
        let cache = DnsCache::with_clock(
            CacheConfig {
                positive_ttl: Duration::from_secs(60),
                negative_ttl: Duration::from_secs(5),
                max_entries: 8,
            },
            now,
        );
        let missing = Cell::new(0);
        let nxdomain = |_: &str, _: u16| {
            missing.set(missing.get() + 1);
            Err(DnsError::Noname)
        };
        assert_eq!(
            cache.resolve("gone.example.com", 443, nxdomain),
            Err(DnsError::Noname)
        );
        assert_eq!(
            cache.resolve("gone.example.com", 443, nxdomain),
            Err(DnsError::Noname)
        );
        assert_eq!(missing.get(), 1, "negative answer cached for its TTL");
        *clock.lock().unwrap() = Duration::from_secs(6);
        assert_eq!(
            cache.resolve("gone.example.com", 443, nxdomain),
            Err(DnsError::Noname)
        );
        assert_eq!(missing.get(), 2, "negative TTL is shorter and must expire");

        // Policy refusal is re-evaluated on every call.
        let denied = Cell::new(0);
        let blocked = |_: &str, _: u16| {
            denied.set(denied.get() + 1);
            Err(DnsError::Denied)
        };
        for _ in 0..3 {
            assert_eq!(
                cache.resolve("blocked.example.com", 443, blocked),
                Err(DnsError::Denied)
            );
        }
        assert_eq!(
            denied.get(),
            3,
            "Denied and transient errors are not cached"
        );
        assert_eq!(cache.stats().negative_hits, 1);
    }

    #[test]
    fn one_entry_per_normalized_name_and_port() {
        let cache = DnsCache::new();
        let calls = Cell::new(0);
        let lookup = |_: &str, _: u16| {
            calls.set(calls.get() + 1);
            Ok(addr())
        };
        cache.resolve("Example.COM.", 80, lookup).unwrap();
        cache.resolve("example.com", 80, lookup).unwrap();
        assert_eq!(calls.get(), 1, "case and trailing dot share one entry");
        cache.resolve("example.com", 443, lookup).unwrap();
        assert_eq!(calls.get(), 2, "port is part of the key");
        assert_eq!(cache.stats().entries, 2);
    }

    #[test]
    fn capacity_is_bounded_and_the_oldest_answer_is_evicted() {
        let (clock, now) = manual_clock();
        let cache = DnsCache::with_clock(
            CacheConfig {
                positive_ttl: Duration::from_secs(60),
                max_entries: 4,
                ..CacheConfig::default()
            },
            now,
        );
        let lookup = |_: &str, _: u16| Ok(addr());
        for i in 0..10u64 {
            *clock.lock().unwrap() = Duration::from_secs(i);
            cache
                .resolve(&format!("h{i}.example.com"), 443, lookup)
                .unwrap();
        }
        let stats = cache.stats();
        assert_eq!(stats.entries, 4, "map stays within max_entries");
        assert_eq!(stats.evictions, 6);
        // The most recent name is still served from cache.
        cache.resolve("h9.example.com", 443, lookup).unwrap();
        assert_eq!(cache.stats().hits, 1);
    }

    #[test]
    fn expired_entries_are_reclaimed_before_a_live_entry_is_evicted() {
        let (clock, now) = manual_clock();
        let cache = DnsCache::with_clock(
            CacheConfig {
                positive_ttl: Duration::from_secs(10),
                max_entries: 2,
                ..CacheConfig::default()
            },
            now,
        );
        let lookup = |_: &str, _: u16| Ok(addr());
        cache.resolve("a.example.com", 443, lookup).unwrap();
        cache.resolve("b.example.com", 443, lookup).unwrap();
        *clock.lock().unwrap() = Duration::from_secs(11);
        cache.resolve("c.example.com", 443, lookup).unwrap();
        cache.resolve("d.example.com", 443, lookup).unwrap();
        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.evictions, 0, "only expired entries were dropped");
    }

    /// End-to-end against a real host: one OS resolution, then cache hits.
    /// Ignored by default because it needs public DNS; run explicitly with
    /// `cargo test -p wineglass-host dns_cache -- --ignored`.
    #[test]
    #[ignore = "needs public DNS; run with --ignored on a networked host"]
    fn real_host_lookup_is_cached_end_to_end() {
        let dns =
            BoundedDns::public_only(|name, port| name == "example.com" && port == 443, |_| true);
        let cached = CachedDns::new(dns);

        let started = Instant::now();
        let first = cached
            .resolve("example.com", 443)
            .expect("first public lookup");
        let first_elapsed = started.elapsed();

        let started = Instant::now();
        let second = cached.resolve("example.com", 443).expect("cached lookup");
        let cached_elapsed = started.elapsed();

        assert!(!first.is_empty());
        assert_eq!(first, second);
        assert_eq!(cached.cache().stats().hits, 1);
        println!(
            "real host example.com: addrs={first:?} first={first_elapsed:?} cached={cached_elapsed:?} {}",
            cached.cache().log_line()
        );
    }
}
