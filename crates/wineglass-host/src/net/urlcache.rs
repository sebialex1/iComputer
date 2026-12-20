//! NSURLCache-equivalent in-memory HTTP response cache for mediated guest GETs.
//!
//! Wineglass runs guest HTTP inside the host process, so the response cache an
//! iOS app expects from `NSURLCache` has to live next to the transport instead
//! of in a guest-side URL loading system. This module implements the subset of
//! RFC 9111 that real apps actually depend on:
//!
//! * only `GET` responses are stored; every other method goes to the network;
//! * a response is stored only when it carries an explicit freshness lifetime
//!   (`Cache-Control: max-age`, a valid `Expires`, or the RFC 9111
//!   `Last-Modified` heuristic), so freshness is never invented;
//! * `Cache-Control: no-store`, `Vary: *`, `no-cache` without a validator, and
//!   responses larger than the whole budget are never stored;
//! * `no-cache` responses that do carry a validator are stored but always
//!   revalidated before use;
//! * a stale entry with an `ETag`/`Last-Modified` validator is refreshed with a
//!   conditional request and the stored body is reused on `304 Not Modified`;
//! * `Vary` is honoured by keeping one entry per distinct varying header set;
//! * storage is bounded by a byte budget with least-recently-used eviction,
//!   which is the analogue of `NSURLCache.memoryCapacity`.
//!
//! Cache stages and store decisions are reported through [`CacheStats`] so a
//! device log line can show measured hit/revalidation counts.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{HttpRequest, HttpResponse, NetworkError, NetworkPolicy};

/// Default in-memory budget for cached response bodies and headers, matching
/// the 8 MiB Apple uses for the shared `NSURLCache` memory capacity idiom.
pub const DEFAULT_MEMORY_CAPACITY: usize = 8 * 1024 * 1024;

/// Heuristic freshness is capped so a very old `Last-Modified` cannot pin a
/// response in memory for an unbounded time. RFC 9111 section 4.2.2 only calls
/// the 10% fraction "typical" and imposes no cap of its own, so the 24 h bound
/// below is a local safety choice, not a standards requirement.
const HEURISTIC_FRESHNESS_CAP: Duration = Duration::from_secs(24 * 60 * 60);

/// Upper bound applied to any stored freshness lifetime, including an explicit
/// `max-age`. Servers do occasionally send absurd values, and an unclamped one
/// would overflow `Instant` arithmetic and pin memory for a process lifetime.
const MAX_FRESHNESS: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Approximate per-entry bookkeeping cost (key, vary list, timestamps), added
/// to the body and header bytes so eviction tracks real memory use closely.
const ENTRY_OVERHEAD: usize = 64;

/// Counters for one cache instance, intended for a single device log line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// GET requests that consulted the cache.
    pub lookups: u64,
    /// Requests served from a fresh entry without touching the network.
    pub hits: u64,
    /// Stale entries confirmed by a `304 Not Modified` and served from memory.
    pub revalidations: u64,
    /// Requests that went to the network with no reusable entry.
    pub misses: u64,
    /// Responses accepted into the cache.
    pub stores: u64,
    /// Responses rejected as uncacheable (policy, size, or status).
    pub uncacheable: u64,
    /// Entries dropped to stay inside the byte budget.
    pub evictions: u64,
    /// Body bytes served from memory rather than the network.
    pub bytes_served: u64,
    /// Body bytes received from the network.
    pub bytes_fetched: u64,
}

impl CacheStats {
    /// Fraction of lookups answered without a network body transfer.
    pub fn hit_rate(&self) -> f64 {
        let served = self.hits + self.revalidations;
        if self.lookups == 0 {
            0.0
        } else {
            served as f64 / self.lookups as f64
        }
    }
}

/// The guest-visible `NSURLRequestCachePolicy` constants, with the raw values
/// declared by `NSURLRequest.h` (0, 1, 2, 3, 4, 5; 4 is
/// `ReloadIgnoringLocalAndRemoteCacheData`). The 1:1 mapping matters because
/// the Foundation layer stores the guest's `cachePolicy` as an integer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestCachePolicy {
    /// Default. Use the protocol's caching logic (RFC 9111 here).
    UseProtocolCachePolicy,
    /// Never read the cache; always load from the originating source.
    ReloadIgnoringLocalCacheData,
    /// Never read the cache, and ask intermediaries to skip their copies too.
    ReloadIgnoringLocalAndRemoteCacheData,
    /// Use cached data regardless of age; load only when nothing is cached.
    ReturnCacheDataElseLoad,
    /// Use cached data exclusively; fail when nothing is cached.
    ReturnCacheDataDontLoad,
    /// Use cached data only if the origin can validate it.
    ReloadRevalidatingCacheData,
}

impl RequestCachePolicy {
    /// Maps the raw `NSURLRequestCachePolicy` value the guest passed to
    /// `NSURLRequest`. Unknown values fall back to the documented default.
    pub fn from_raw(raw: i64) -> Self {
        match raw {
            1 => Self::ReloadIgnoringLocalCacheData,
            2 => Self::ReturnCacheDataElseLoad,
            3 => Self::ReturnCacheDataDontLoad,
            4 => Self::ReloadIgnoringLocalAndRemoteCacheData,
            5 => Self::ReloadRevalidatingCacheData,
            _ => Self::UseProtocolCachePolicy,
        }
    }

    pub fn raw_value(self) -> i64 {
        match self {
            Self::UseProtocolCachePolicy => 0,
            Self::ReloadIgnoringLocalCacheData => 1,
            Self::ReturnCacheDataElseLoad => 2,
            Self::ReturnCacheDataDontLoad => 3,
            Self::ReloadIgnoringLocalAndRemoteCacheData => 4,
            Self::ReloadRevalidatingCacheData => 5,
        }
    }
}

/// Outcome of caching a response, for callers that log store decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreOutcome {
    Stored,
    /// Rejected, with a short reason suitable for a log line.
    NotStored(&'static str),
}

/// What a lookup found, kept explicit so callers can log the exact stage.
#[derive(Debug, Clone)]
pub enum Lookup {
    /// A fresh entry; no network traffic is needed.
    Fresh(HttpResponse),
    /// A stale entry with a validator; issue a conditional request.
    Revalidate,
    /// A stale entry with no validator; it was dropped and must be refetched.
    Stale,
    /// Nothing cached for this request.
    Absent,
}

#[derive(Debug, Clone)]
struct Entry {
    response: HttpResponse,
    /// Lowercased `Vary` field names plus the request values seen at store time.
    vary_names: Vec<String>,
    vary_values: Vec<String>,
    /// Absolute monotonic deadline; `now >= fresh_until` means stale.
    fresh_until: Instant,
    etag: Option<String>,
    last_modified: Option<String>,
    last_used: u64,
    size: usize,
}

impl Entry {
    fn validator(&self) -> bool {
        self.etag.is_some() || self.last_modified.is_some()
    }

    fn matches(&self, req: &HttpRequest) -> bool {
        self.vary_names
            .iter()
            .zip(&self.vary_values)
            .all(|(name, stored)| request_header(req, name).unwrap_or("") == stored)
    }
}

/// Bounded in-memory cache for mediated guest HTTP responses.
#[derive(Debug)]
pub struct UrlCache {
    capacity: usize,
    bytes: usize,
    clock: u64,
    entries: HashMap<String, Vec<Entry>>,
    stats: CacheStats,
}

impl Default for UrlCache {
    fn default() -> Self {
        Self::new(DEFAULT_MEMORY_CAPACITY)
    }
}

impl UrlCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            bytes: 0,
            clock: 0,
            entries: HashMap::new(),
            stats: CacheStats::default(),
        }
    }

    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Approximate bytes currently held, used by the launcher's diagnostics.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Number of stored response variants (one per distinct `Vary` signature).
    pub fn len(&self) -> usize {
        self.entries.values().map(Vec::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Shrinking the budget evicts least-recently-used entries immediately.
    pub fn set_capacity(&mut self, capacity: usize) {
        self.capacity = capacity;
        self.evict_to_fit(0);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    /// Cache-only lookup: returns a response only when the entry is still fresh.
    pub fn get(&mut self, req: &HttpRequest) -> Option<HttpResponse> {
        if !is_get(req) {
            return None;
        }
        self.stats.lookups += 1;
        match self.lookup(req) {
            Lookup::Fresh(response) => {
                self.stats.hits += 1;
                self.stats.bytes_served += response.body.len() as u64;
                Some(response)
            }
            _ => None,
        }
    }

    /// Returns a cached response of any age, including a stale one, which is
    /// what `NSURLRequestReturnCacheDataDontLoad` needs when offline.
    pub fn get_including_stale(&mut self, req: &HttpRequest) -> Option<HttpResponse> {
        if !is_get(req) {
            return None;
        }
        self.clock += 1;
        let clock = self.clock;
        let entry = self
            .entries
            .get_mut(&req.url)?
            .iter_mut()
            .find(|entry| entry.matches(req))?;
        entry.last_used = clock;
        Some(entry.response.clone())
    }

    /// Stores a response if the policy allows it. Never panics and never blocks.
    pub fn store(&mut self, req: &HttpRequest, resp: &HttpResponse) -> StoreOutcome {
        if !is_get(req) {
            self.stats.uncacheable += 1;
            return StoreOutcome::NotStored("method");
        }
        let plan = match store_plan(req, resp) {
            Ok(plan) => plan,
            Err(reason) => {
                self.stats.uncacheable += 1;
                return StoreOutcome::NotStored(reason);
            }
        };
        let size = response_size(&req.url, resp, &plan);
        if size > self.capacity {
            self.stats.uncacheable += 1;
            return StoreOutcome::NotStored("too-large");
        }

        self.clock += 1;
        let entry = Entry {
            response: resp.clone(),
            vary_names: plan.vary_names,
            vary_values: plan.vary_values,
            fresh_until: Instant::now()
                .checked_add(plan.fresh_for)
                .unwrap_or_else(Instant::now),
            etag: plan.etag,
            last_modified: plan.last_modified,
            last_used: self.clock,
            size,
        };

        // Replace a variant with the same Vary signature instead of growing.
        let slot = self.entries.entry(req.url.clone()).or_default();
        if let Some(pos) = slot.iter().position(|existing| {
            existing.vary_names == entry.vary_names && existing.vary_values == entry.vary_values
        }) {
            let old = slot.remove(pos);
            self.bytes = self.bytes.saturating_sub(old.size);
        }
        self.bytes += size;
        slot.push(entry);
        self.stats.stores += 1;
        self.evict_to_fit(0);
        StoreOutcome::Stored
    }

    /// Drops every stored variant for `url` (used when a caller clears state).
    pub fn remove(&mut self, url: &str) {
        if let Some(entries) = self.entries.remove(url) {
            for entry in entries {
                self.bytes = self.bytes.saturating_sub(entry.size);
            }
        }
    }

    /// Cache-aware GET through the mediated transport.
    pub fn get_or_fetch(
        &mut self,
        req: &HttpRequest,
        policy: NetworkPolicy,
    ) -> Result<HttpResponse, NetworkError> {
        self.get_or_fetch_with(req, |request| super::execute_http(request, policy))
    }

    /// Cache-aware GET with an injectable transport, so callers can keep their
    /// own routing (strict public HTTPS, offline switches, trace hooks).
    pub fn get_or_fetch_with<F>(
        &mut self,
        req: &HttpRequest,
        fetch: F,
    ) -> Result<HttpResponse, NetworkError>
    where
        F: Fn(&HttpRequest) -> Result<HttpResponse, NetworkError>,
    {
        if !is_get(req) {
            return fetch(req);
        }
        self.stats.lookups += 1;
        match self.lookup(req) {
            Lookup::Fresh(response) => {
                self.stats.hits += 1;
                self.stats.bytes_served += response.body.len() as u64;
                Ok(response)
            }
            Lookup::Revalidate => self.revalidate_with(req, &fetch),
            Lookup::Stale | Lookup::Absent => self.fetch_and_store(req, &fetch),
        }
    }

    /// Applies one of the documented `NSURLRequestCachePolicy` behaviours to a
    /// GET, using `fetch` as the originating source.
    pub fn get_with_policy<F>(
        &mut self,
        req: &HttpRequest,
        policy: RequestCachePolicy,
        fetch: F,
    ) -> Result<HttpResponse, NetworkError>
    where
        F: Fn(&HttpRequest) -> Result<HttpResponse, NetworkError>,
    {
        match policy {
            RequestCachePolicy::UseProtocolCachePolicy => self.get_or_fetch_with(req, fetch),
            RequestCachePolicy::ReloadIgnoringLocalCacheData
            | RequestCachePolicy::ReloadIgnoringLocalAndRemoteCacheData => {
                if !is_get(req) {
                    return fetch(req);
                }
                self.stats.lookups += 1;
                let mut request = req.clone();
                if policy == RequestCachePolicy::ReloadIgnoringLocalAndRemoteCacheData {
                    // Everything Apple documents for this policy: ask proxies and
                    // other intermediaries to disregard their copies too.
                    request
                        .headers
                        .push(("Cache-Control".into(), "no-cache".into()));
                    request.headers.push(("Pragma".into(), "no-cache".into()));
                }
                self.fetch_and_store(&request, &fetch)
            }
            RequestCachePolicy::ReturnCacheDataElseLoad => {
                if !is_get(req) {
                    return fetch(req);
                }
                self.stats.lookups += 1;
                match self.get_including_stale(req) {
                    Some(response) => {
                        self.stats.hits += 1;
                        self.stats.bytes_served += response.body.len() as u64;
                        Ok(response)
                    }
                    None => self.fetch_and_store(req, &fetch),
                }
            }
            RequestCachePolicy::ReturnCacheDataDontLoad => {
                if !is_get(req) {
                    return fetch(req);
                }
                self.stats.lookups += 1;
                match self.get_including_stale(req) {
                    Some(response) => {
                        self.stats.hits += 1;
                        self.stats.bytes_served += response.body.len() as u64;
                        Ok(response)
                    }
                    None => Err(NetworkError::Io(
                        "no cached response (NSURLRequestReturnCacheDataDontLoad)".into(),
                    )),
                }
            }
            RequestCachePolicy::ReloadRevalidatingCacheData => {
                if !is_get(req) {
                    return fetch(req);
                }
                self.stats.lookups += 1;
                if self.has_validator(req) {
                    // Validators exist, so the origin can confirm the copy even
                    // when it is still fresh.
                    self.revalidate_with(req, &fetch)
                } else {
                    self.fetch_and_store(req, &fetch)
                }
            }
        }
    }

    fn fetch_and_store<F>(
        &mut self,
        req: &HttpRequest,
        fetch: &F,
    ) -> Result<HttpResponse, NetworkError>
    where
        F: Fn(&HttpRequest) -> Result<HttpResponse, NetworkError>,
    {
        self.stats.misses += 1;
        let response = fetch(req)?;
        self.stats.bytes_fetched += response.body.len() as u64;
        self.store(req, &response);
        Ok(response)
    }

    fn revalidate_with<F>(
        &mut self,
        req: &HttpRequest,
        fetch: &F,
    ) -> Result<HttpResponse, NetworkError>
    where
        F: Fn(&HttpRequest) -> Result<HttpResponse, NetworkError>,
    {
        let conditional = self.conditional_request(req);
        let response = fetch(&conditional)?;
        self.stats.bytes_fetched += response.body.len() as u64;
        if response.status_code == 304 {
            if let Some(merged) = self.refresh_from_304(req, &response) {
                self.stats.revalidations += 1;
                self.stats.bytes_served += merged.body.len() as u64;
                return Ok(merged);
            }
            // The entry disappeared between lookup and the 304, so the empty
            // 304 body cannot answer the request: ask again unconditionally.
            return self.fetch_and_store(req, fetch);
        }
        self.stats.misses += 1;
        self.store(req, &response);
        Ok(response)
    }

    fn has_validator(&self, req: &HttpRequest) -> bool {
        self.entries
            .get(&req.url)
            .and_then(|entries| entries.iter().find(|entry| entry.matches(req)))
            .is_some_and(Entry::validator)
    }

    fn lookup(&mut self, req: &HttpRequest) -> Lookup {
        self.clock += 1;
        let clock = self.clock;
        let now = Instant::now();
        let Some(entries) = self.entries.get_mut(&req.url) else {
            return Lookup::Absent;
        };
        let Some(index) = entries.iter().position(|entry| entry.matches(req)) else {
            return Lookup::Absent;
        };
        let fresh = entries[index].fresh_until > now;
        let has_validator = entries[index].validator();
        if fresh {
            entries[index].last_used = clock;
            return Lookup::Fresh(entries[index].response.clone());
        }
        if has_validator {
            entries[index].last_used = clock;
            return Lookup::Revalidate;
        }
        let dropped = entries.remove(index);
        self.bytes = self.bytes.saturating_sub(dropped.size);
        Lookup::Stale
    }

    /// Builds the conditional request for a stale entry's validators.
    fn conditional_request(&mut self, req: &HttpRequest) -> HttpRequest {
        let mut conditional = req.clone();
        let Some(entries) = self.entries.get(&req.url) else {
            return conditional;
        };
        let Some(entry) = entries.iter().find(|entry| entry.matches(req)) else {
            return conditional;
        };
        if let Some(etag) = &entry.etag {
            conditional
                .headers
                .push(("If-None-Match".into(), etag.clone()));
        }
        if let Some(last_modified) = &entry.last_modified {
            conditional
                .headers
                .push(("If-Modified-Since".into(), last_modified.clone()));
        }
        conditional
    }

    /// Applies a `304 Not Modified` to the stored entry: keeps the body, takes
    /// the refreshed headers, and restarts the freshness clock.
    fn refresh_from_304(
        &mut self,
        req: &HttpRequest,
        not_modified: &HttpResponse,
    ) -> Option<HttpResponse> {
        let entries = self.entries.get_mut(&req.url)?;
        let entry = entries.iter_mut().find(|entry| entry.matches(req))?;
        for (name, value) in &not_modified.headers {
            // Framing headers describe the 304 itself, not the stored body.
            if matches!(
                name.as_str(),
                "content-length" | "transfer-encoding" | "connection"
            ) {
                continue;
            }
            entry.response.headers.insert(name.clone(), value.clone());
        }
        let (fresh_for, etag, last_modified) = freshness(&entry.response, SystemTime::now());
        entry.fresh_until = Instant::now() + fresh_for;
        if etag.is_some() {
            entry.etag = etag;
        }
        if last_modified.is_some() {
            entry.last_modified = last_modified;
        }
        Some(entry.response.clone())
    }

    fn evict_to_fit(&mut self, reserve: usize) {
        let budget = self.capacity.saturating_sub(reserve);
        while self.bytes > budget {
            // Pick the coldest entry by use clock, not by map iteration order.
            let mut victim: Option<(String, usize, u64, usize)> = None;
            for (url, entries) in &self.entries {
                for (index, entry) in entries.iter().enumerate() {
                    if victim
                        .as_ref()
                        .map_or(true, |(_, _, coldest, _)| entry.last_used < *coldest)
                    {
                        victim = Some((url.clone(), index, entry.last_used, entry.size));
                    }
                }
            }
            let Some((url, index, _, size)) = victim else {
                break;
            };
            let mut emptied = false;
            if let Some(slot) = self.entries.get_mut(&url) {
                slot.remove(index);
                emptied = slot.is_empty();
            }
            if emptied {
                self.entries.remove(&url);
            }
            self.bytes = self.bytes.saturating_sub(size);
            self.stats.evictions += 1;
        }
    }
}

/// Plan computed before taking a mutable borrow of the cache.
struct StorePlan {
    fresh_for: Duration,
    vary_names: Vec<String>,
    vary_values: Vec<String>,
    etag: Option<String>,
    last_modified: Option<String>,
}

fn is_get(req: &HttpRequest) -> bool {
    req.method.eq_ignore_ascii_case("GET")
}

fn request_header<'a>(req: &'a HttpRequest, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn header<'a>(resp: &'a HttpResponse, name: &str) -> Option<&'a str> {
    if let Some(value) = resp.headers.get(name) {
        return Some(value.as_str());
    }
    resp.headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn response_size(url: &str, resp: &HttpResponse, plan: &StorePlan) -> usize {
    let headers: usize = resp
        .headers
        .iter()
        .map(|(name, value)| name.len() + value.len() + 4)
        .sum();
    let vary: usize = plan
        .vary_names
        .iter()
        .zip(&plan.vary_values)
        .map(|(name, value)| name.len() + value.len() + 2)
        .sum();
    url.len() + resp.body.len() + headers + vary + ENTRY_OVERHEAD
}

/// Cacheable status codes: the ones a private cache may reuse (RFC 9111 §3
/// plus the heuristically cacheable set), minus partial content, which would
/// need range reassembly we do not implement.
fn cacheable_status(status: u16) -> bool {
    matches!(status, 200 | 203 | 204 | 301 | 308 | 404 | 410)
}

#[derive(Debug, Default)]
struct CacheControl {
    no_store: bool,
    no_cache: bool,
    max_age: Option<u64>,
}

fn parse_cache_control(resp: &HttpResponse) -> CacheControl {
    let mut parsed = CacheControl::default();
    let Some(raw) = header(resp, "cache-control") else {
        return parsed;
    };
    for directive in raw.split(',') {
        let directive = directive.trim();
        if directive.is_empty() {
            continue;
        }
        let (name, value) = match directive.split_once('=') {
            Some((name, value)) => (name.trim(), Some(value.trim())),
            None => (directive, None),
        };
        if name.eq_ignore_ascii_case("no-store") {
            parsed.no_store = true;
        } else if name.eq_ignore_ascii_case("no-cache") {
            parsed.no_cache = true;
        } else if name.eq_ignore_ascii_case("max-age") {
            let value = value.unwrap_or("").trim_matches('"');
            parsed.max_age = value.parse::<u64>().ok();
        }
    }
    parsed
}

/// Seconds of `Age` the response already had when it reached us, so a cached
/// copy does not outlive the origin's max-age.
fn age_seconds(resp: &HttpResponse) -> u64 {
    header(resp, "age")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Freshness lifetime plus validators for a response, per RFC 9111 §4.2.
fn freshness(resp: &HttpResponse, now: SystemTime) -> (Duration, Option<String>, Option<String>) {
    let control = parse_cache_control(resp);
    let etag = header(resp, "etag").map(str::to_string);
    let last_modified = header(resp, "last-modified").map(str::to_string);
    let lifetime = if control.no_cache {
        Duration::ZERO
    } else if let Some(max_age) = control.max_age {
        Duration::from_secs(max_age.saturating_sub(age_seconds(resp)))
    } else if let Some(expires) = header(resp, "expires").and_then(parse_http_date) {
        let reference = header(resp, "date")
            .and_then(parse_http_date)
            .or_else(|| {
                now.duration_since(UNIX_EPOCH)
                    .ok()
                    .map(|d| d.as_secs() as i64)
            })
            .unwrap_or(0);
        Duration::from_secs(expires.saturating_sub(reference) as u64)
    } else if let (Some(modified), Some(reference)) = (
        last_modified.as_deref().and_then(parse_http_date),
        header(resp, "date").and_then(parse_http_date).or_else(|| {
            now.duration_since(UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs() as i64)
        }),
    ) {
        // RFC 9111 §4.2.2 heuristic: 10% of the time since Last-Modified.
        let age = reference.saturating_sub(modified) as u64;
        Duration::from_secs(age / 10).min(HEURISTIC_FRESHNESS_CAP)
    } else {
        Duration::ZERO
    };
    (lifetime, etag, last_modified)
}

fn store_plan(req: &HttpRequest, resp: &HttpResponse) -> Result<StorePlan, &'static str> {
    if !cacheable_status(resp.status_code) {
        return Err("status");
    }
    let control = parse_cache_control(resp);
    if control.no_store {
        return Err("no-store");
    }
    let (fresh_for, etag, last_modified) = freshness(resp, SystemTime::now());

    let mut vary_names = Vec::new();
    let mut vary_values = Vec::new();
    if let Some(vary) = header(resp, "vary") {
        for field in vary.split(',') {
            let field = field.trim();
            if field.is_empty() {
                continue;
            }
            if field == "*" {
                return Err("vary-star");
            }
            let name = field.to_ascii_lowercase();
            let value = request_header(req, &name).unwrap_or("").to_string();
            vary_names.push(name);
            vary_values.push(value);
        }
    }

    let has_validator = etag.is_some() || last_modified.is_some();
    if control.no_cache && !has_validator {
        // Storing it would only produce a guaranteed refetch; keep memory free.
        return Err("no-cache-unvalidatable");
    }
    if fresh_for.is_zero() && !has_validator {
        return Err("no-freshness");
    }

    Ok(StorePlan {
        fresh_for: fresh_for.min(MAX_FRESHNESS),
        vary_names,
        vary_values,
        etag,
        last_modified,
    })
}

/// Parses an IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`) into Unix seconds.
/// Other HTTP-date forms are treated as absent, which makes the caller fall
/// back to the next freshness source instead of guessing.
pub fn parse_http_date(raw: &str) -> Option<i64> {
    let tokens: Vec<&str> = raw
        .split(|c: char| c == ' ' || c == ',' || c == '\t')
        .filter(|token| !token.is_empty())
        .collect();
    let tokens = if tokens.len() == 6 {
        &tokens[..]
    } else {
        return None;
    };
    let day: u32 = tokens[1].parse().ok()?;
    let month = match tokens[2].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i64 = tokens[3].parse().ok()?;
    if !(1900..=9999).contains(&year) {
        return None;
    }
    let mut clock = tokens[4].split(':');
    let hour: i64 = clock.next()?.parse().ok()?;
    let minute: i64 = clock.next()?.parse().ok()?;
    let second: i64 = clock.next()?.parse().ok()?;
    if clock.next().is_some() || hour > 23 || minute > 59 || second > 60 || !(1..=31).contains(&day)
    {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`), so date maths needs no external crate.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = (month as i64 + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Minimal HTTP/1.1 server: serves one canned raw response per connection
    /// and records each request head so tests can assert conditional headers.
    struct Fixture {
        port: u16,
        hits: Arc<AtomicUsize>,
        seen: Arc<Mutex<Vec<String>>>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Fixture {
        fn spawn(responses: Vec<String>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let hits = Arc::new(AtomicUsize::new(0));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let counter = Arc::clone(&hits);
            let log = Arc::clone(&seen);
            let handle = std::thread::spawn(move || {
                for response in responses {
                    let Ok((mut stream, _)) = listener.accept() else {
                        return;
                    };
                    let mut buf = [0u8; 2048];
                    let read = stream.read(&mut buf).unwrap_or(0);
                    log.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..read]).to_string());
                    counter.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            Self {
                port,
                hits,
                seen,
                handle: Some(handle),
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.port)
        }

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }

        fn finish(&mut self) {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn response(status: &str, headers: &[(&str, &str)], body: &str) -> String {
        let mut out = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
        for (name, value) in headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        out.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        out
    }

    fn local_policy() -> NetworkPolicy {
        NetworkPolicy {
            allow_local_network: true,
        }
    }

    fn synthetic(_url: &str, cache_control: &str, body: &str) -> HttpResponse {
        let raw = response("200 OK", &[("Cache-Control", cache_control)], body);
        super::super::parse_http_response(raw.as_bytes()).expect("fixture parses")
    }

    #[test]
    fn fresh_get_is_served_from_memory_without_a_second_request() {
        let mut fixture = Fixture::spawn(vec![response(
            "200 OK",
            &[
                ("Cache-Control", "max-age=60"),
                ("Content-Type", "text/plain"),
            ],
            "cached-body",
        )]);
        let mut cache = UrlCache::new(DEFAULT_MEMORY_CAPACITY);
        let url = fixture.url("/report");

        let first = cache
            .get_or_fetch(&HttpRequest::get(url.as_str()), local_policy())
            .expect("first GET succeeds");
        assert_eq!(String::from_utf8_lossy(&first.body), "cached-body");
        assert_eq!(fixture.hits(), 1);

        let second = cache
            .get_or_fetch(&HttpRequest::get(url.as_str()), local_policy())
            .expect("second GET succeeds");
        assert_eq!(String::from_utf8_lossy(&second.body), "cached-body");
        // The fixture only accepts one connection; reaching it twice would hang.
        assert_eq!(fixture.hits(), 1);

        let stats = cache.stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.stores, 1);
        assert_eq!(stats.bytes_served, "cached-body".len() as u64);
        assert_eq!(stats.hit_rate(), 0.5);
        fixture.finish();
    }

    #[test]
    fn stale_entry_revalidates_conditionally_and_reuses_the_body_on_304() {
        let etag = "\"v1\"";
        let first = response(
            "200 OK",
            &[("Cache-Control", "max-age=0"), ("ETag", etag)],
            "version-one",
        );
        let not_modified = response(
            "304 Not Modified",
            &[("ETag", etag), ("Cache-Control", "max-age=60")],
            "",
        );
        let mut fixture = Fixture::spawn(vec![first, not_modified]);
        let mut cache = UrlCache::new(DEFAULT_MEMORY_CAPACITY);
        let url = fixture.url("/feed");

        let first_body = cache
            .get_or_fetch(&HttpRequest::get(url.as_str()), local_policy())
            .expect("initial GET succeeds");
        assert_eq!(String::from_utf8_lossy(&first_body.body), "version-one");

        let revalidated = cache
            .get_or_fetch(&HttpRequest::get(url.as_str()), local_policy())
            .expect("revalidation succeeds");
        assert_eq!(
            String::from_utf8_lossy(&revalidated.body),
            "version-one",
            "304 must reuse the stored body"
        );
        assert_eq!(fixture.hits(), 2);

        let seen = fixture.seen.lock().unwrap();
        assert!(
            seen[1].contains("If-None-Match: \"v1\""),
            "conditional request missing validator: {:?}",
            seen[1]
        );
        drop(seen);

        let stats = cache.stats();
        assert_eq!(stats.revalidations, 1);
        // Only the 304 path served a body from memory; the first GET was network.
        assert_eq!(stats.bytes_served, "version-one".len() as u64);

        // The 304's max-age=60 made the entry fresh, so this third GET is local.
        let fresh = cache
            .get_or_fetch(&HttpRequest::get(url.as_str()), local_policy())
            .expect("fresh GET after revalidation");
        assert_eq!(String::from_utf8_lossy(&fresh.body), "version-one");
        assert_eq!(fixture.hits(), 2, "fresh entry must not touch the network");
        assert_eq!(cache.stats().hits, 1);
        fixture.finish();
    }

    #[test]
    fn no_store_and_post_always_reach_the_network() {
        let mut fixture = Fixture::spawn(vec![
            response("200 OK", &[("Cache-Control", "no-store")], "secret-1"),
            response("200 OK", &[("Cache-Control", "no-store")], "secret-2"),
        ]);
        let mut cache = UrlCache::new(DEFAULT_MEMORY_CAPACITY);
        let url = fixture.url("/token");
        let mut bodies = Vec::new();
        for _ in 0..2 {
            let response = cache
                .get_or_fetch(&HttpRequest::get(url.as_str()), local_policy())
                .expect("GET succeeds");
            bodies.push(String::from_utf8_lossy(&response.body).to_string());
        }
        assert_eq!(
            bodies,
            ["secret-1", "secret-2"],
            "each no-store GET hits the origin"
        );
        assert_eq!(fixture.hits(), 2);
        assert_eq!(cache.stats().stores, 0);
        assert_eq!(cache.stats().uncacheable, 2);
        assert_eq!(cache.stats().hits, 0);

        // POST bypasses the cache entirely, even for a cacheable 200.
        let post = HttpRequest {
            method: "POST".into(),
            ..HttpRequest::get(url.as_str())
        };
        let mut response_ok = HttpResponse {
            status_code: 200,
            headers: HashMap::new(),
            body: b"posted".to_vec(),
        };
        response_ok
            .headers
            .insert("cache-control".into(), "max-age=60".into());
        assert_eq!(
            cache.store(&post, &response_ok),
            StoreOutcome::NotStored("method")
        );
        assert!(cache.get_including_stale(&post).is_none());
        assert!(cache.is_empty());
        fixture.finish();
    }

    #[test]
    fn vary_creates_one_entry_per_request_header_value() {
        let varied = |body: &str| {
            response(
                "200 OK",
                &[("Cache-Control", "max-age=60"), ("Vary", "Accept-Language")],
                body,
            )
        };
        let mut fixture = Fixture::spawn(vec![varied("english"), varied("deutsch")]);
        let mut cache = UrlCache::new(DEFAULT_MEMORY_CAPACITY);
        let url = fixture.url("/i18n");

        let request = |language: &str| HttpRequest {
            headers: vec![("Accept-Language".into(), language.into())],
            ..HttpRequest::get(url.as_str())
        };

        let english = cache
            .get_or_fetch(&request("en-GB"), local_policy())
            .expect("english GET");
        assert_eq!(String::from_utf8_lossy(&english.body), "english");
        let deutsch = cache
            .get_or_fetch(&request("de-DE"), local_policy())
            .expect("german GET");
        assert_eq!(
            String::from_utf8_lossy(&deutsch.body),
            "deutsch",
            "a different Vary value must not reuse the english entry"
        );
        assert_eq!(fixture.hits(), 2);
        assert_eq!(cache.len(), 2);

        // Repeating either variant is a local hit.
        let again = cache
            .get_or_fetch(&request("en-GB"), local_policy())
            .expect("repeat GET");
        assert_eq!(String::from_utf8_lossy(&again.body), "english");
        assert_eq!(fixture.hits(), 2);
        assert_eq!(cache.stats().hits, 1);
        fixture.finish();
    }

    #[test]
    fn expiring_and_uncacheable_responses_are_classified_from_headers() {
        // max-age counts down by the Age the response already carried.
        let stale_on_arrival = response(
            "200 OK",
            &[("Cache-Control", "max-age=30"), ("Age", "30")],
            "old",
        );
        let parsed = super::super::parse_http_response(stale_on_arrival.as_bytes()).unwrap();
        let plan = store_plan(&HttpRequest::get("http://example.test/x"), &parsed);
        assert_eq!(
            plan.err(),
            Some("no-freshness"),
            "Age exhausted max-age with no validator"
        );

        // Expires is authoritative when there is no max-age.
        let expiring = response(
            "200 OK",
            &[
                ("Date", "Sun, 06 Nov 1994 08:49:37 GMT"),
                ("Expires", "Sun, 06 Nov 1994 08:50:37 GMT"),
            ],
            "later",
        );
        let parsed = super::super::parse_http_response(expiring.as_bytes()).unwrap();
        let plan =
            store_plan(&HttpRequest::get("http://example.test/x"), &parsed).expect("cacheable");
        assert_eq!(plan.fresh_for, Duration::from_secs(60));

        // A Last-Modified far in the past gives the 10% heuristic, capped at 24h.
        let heuristic = response(
            "200 OK",
            &[
                ("Date", "Thu, 01 Jan 1970 00:00:00 GMT"),
                ("Last-Modified", "Wed, 01 Jan 1969 00:00:00 GMT"),
            ],
            "old-but-revalidatable",
        );
        let parsed = super::super::parse_http_response(heuristic.as_bytes()).unwrap();
        let plan =
            store_plan(&HttpRequest::get("http://example.test/x"), &parsed).expect("cacheable");
        assert_eq!(plan.fresh_for, HEURISTIC_FRESHNESS_CAP);
        assert!(plan.last_modified.is_some());

        // Vary: * and non-cacheable statuses are rejected.
        let vary_star = response(
            "200 OK",
            &[("Cache-Control", "max-age=60"), ("Vary", "*")],
            "x",
        );
        let parsed = super::super::parse_http_response(vary_star.as_bytes()).unwrap();
        assert_eq!(
            store_plan(&HttpRequest::get("http://example.test/x"), &parsed).err(),
            Some("vary-star")
        );
        let created = response("201 Created", &[("Cache-Control", "max-age=60")], "new");
        let parsed = super::super::parse_http_response(created.as_bytes()).unwrap();
        assert_eq!(
            store_plan(&HttpRequest::get("http://example.test/x"), &parsed).err(),
            Some("status")
        );
    }

    #[test]
    fn http_date_parser_handles_imf_fixdate_only() {
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT"), None);
        assert_eq!(parse_http_date("Sun Nov  6 08:49:37 1994"), None);
        assert_eq!(parse_http_date("not a date"), None);
    }

    #[test]
    fn lru_eviction_keeps_the_budget_and_drops_the_coldest_entry() {
        let body = "0123456789";
        let mut cache = UrlCache::new(4096);
        let cacheable = |url: &str| synthetic(url, "max-age=600", body);
        for index in 0..3 {
            let url = format!("http://example.test/{index}");
            let request = HttpRequest::get(url.as_str());
            assert_eq!(
                cache.store(&request, &cacheable(&url)),
                StoreOutcome::Stored
            );
        }
        assert_eq!(cache.len(), 3);

        // Touch only the newest entry, then shrink to a single-entry budget.
        let newest = HttpRequest::get("http://example.test/2");
        assert!(cache.get(&newest).is_some());
        let one_entry = cache.bytes() / 3 + ENTRY_OVERHEAD;
        cache.set_capacity(one_entry);

        assert!(
            cache.bytes() <= cache.capacity(),
            "{} > {}",
            cache.bytes(),
            cache.capacity()
        );
        assert!(
            cache.get(&newest).is_some(),
            "most recently used entry must survive eviction"
        );
        assert!(cache.stats().evictions >= 1);
    }

    #[test]
    fn eviction_holds_the_budget_exactly_after_the_fix() {
        // Regression guard: `store` used to reserve the new entry's own size,
        // which evicted a second entry and left the cache under-filled.
        let mut cache = UrlCache::new(DEFAULT_MEMORY_CAPACITY);
        let first = "http://example.test/a";
        let stored = synthetic(first, "max-age=600", "0123456789");
        assert_eq!(
            cache.store(&HttpRequest::get(first), &stored),
            StoreOutcome::Stored
        );
        let entry_size = cache.bytes();
        assert!(entry_size > 0);
        cache.set_capacity(entry_size * 2);
        assert_eq!(
            cache.len(),
            1,
            "shrinking to a fitting budget evicts nothing"
        );

        for url in ["http://example.test/b", "http://example.test/c"] {
            let response = synthetic(url, "max-age=600", "0123456789");
            assert_eq!(
                cache.store(&HttpRequest::get(url), &response),
                StoreOutcome::Stored
            );
        }
        // Three entries of `entry_size` bytes against a two-entry budget.
        assert_eq!(cache.len(), 2, "exactly one entry had to go");
        assert!(cache.bytes() <= cache.capacity());
        assert!(
            cache.get(&HttpRequest::get(first)).is_none(),
            "coldest entry evicted"
        );
        assert!(cache
            .get(&HttpRequest::get("http://example.test/b"))
            .is_some());
        assert!(cache
            .get(&HttpRequest::get("http://example.test/c"))
            .is_some());
        assert_eq!(cache.stats().evictions, 1);
    }

    #[test]
    fn absurd_max_age_is_clamped_instead_of_overflowing_the_deadline() {
        let raw = response(
            "200 OK",
            &[("Cache-Control", "max-age=18446744073709551615")],
            "forever",
        );
        let parsed = super::super::parse_http_response(raw.as_bytes()).unwrap();
        let plan =
            store_plan(&HttpRequest::get("http://example.test/x"), &parsed).expect("cacheable");
        assert_eq!(plan.fresh_for, MAX_FRESHNESS);

        let mut cache = UrlCache::new(DEFAULT_MEMORY_CAPACITY);
        let url = "http://example.test/forever";
        assert_eq!(
            cache.store(&HttpRequest::get(url), &parsed),
            StoreOutcome::Stored
        );
        assert!(
            cache.get(&HttpRequest::get(url)).is_some(),
            "still fresh, no panic"
        );
    }

    #[test]
    fn request_cache_policy_raw_values_match_nsurlrequest() {
        for (raw, policy) in [
            (0, RequestCachePolicy::UseProtocolCachePolicy),
            (1, RequestCachePolicy::ReloadIgnoringLocalCacheData),
            (2, RequestCachePolicy::ReturnCacheDataElseLoad),
            (3, RequestCachePolicy::ReturnCacheDataDontLoad),
            (4, RequestCachePolicy::ReloadIgnoringLocalAndRemoteCacheData),
            (5, RequestCachePolicy::ReloadRevalidatingCacheData),
        ] {
            assert_eq!(RequestCachePolicy::from_raw(raw), policy);
            assert_eq!(policy.raw_value(), raw);
        }
        // Unknown values degrade to the documented default rather than erroring.
        assert_eq!(
            RequestCachePolicy::from_raw(99),
            RequestCachePolicy::UseProtocolCachePolicy
        );
        assert_eq!(
            RequestCachePolicy::from_raw(-1),
            RequestCachePolicy::UseProtocolCachePolicy
        );
    }

    #[test]
    fn policy_reload_ignoring_local_cache_data_bypasses_a_fresh_entry() {
        let mut fixture = Fixture::spawn(vec![
            response("200 OK", &[("Cache-Control", "max-age=60")], "alpha"),
            response("200 OK", &[("Cache-Control", "max-age=60")], "beta"),
        ]);
        let mut cache = UrlCache::new(DEFAULT_MEMORY_CAPACITY);
        let url = fixture.url("/poll");
        cache
            .get_or_fetch(&HttpRequest::get(url.as_str()), local_policy())
            .expect("prime the cache");

        let response = cache
            .get_with_policy(
                &HttpRequest::get(url.as_str()),
                RequestCachePolicy::ReloadIgnoringLocalCacheData,
                |request| super::super::execute_http(request, local_policy()),
            )
            .expect("reload succeeds");
        assert_eq!(String::from_utf8_lossy(&response.body), "beta");
        assert_eq!(fixture.hits(), 2, "the policy must reach the origin");
        assert_eq!(cache.stats().misses, 2);
        assert_eq!(cache.stats().hits, 0);
        fixture.finish();
    }

    #[test]
    fn policy_return_cache_data_dont_load_reads_the_cache_only() {
        let mut fixture = Fixture::spawn(vec![response(
            "200 OK",
            &[("Cache-Control", "max-age=60")],
            "offline-ok",
        )]);
        let mut cache = UrlCache::new(DEFAULT_MEMORY_CAPACITY);
        let url = fixture.url("/mail");
        cache
            .get_or_fetch(&HttpRequest::get(url.as_str()), local_policy())
            .expect("prime the cache");

        let cached = cache
            .get_with_policy(
                &HttpRequest::get(url.as_str()),
                RequestCachePolicy::ReturnCacheDataDontLoad,
                |_| panic!("returnCacheDataDontLoad must not touch the network"),
            )
            .expect("cached copy is returned");
        assert_eq!(String::from_utf8_lossy(&cached.body), "offline-ok");
        assert_eq!(fixture.hits(), 1);

        // No cached copy: the load fails instead of going to the origin.
        let missing = cache.get_with_policy(
            &HttpRequest::get("http://127.0.0.1:9/uncached"),
            RequestCachePolicy::ReturnCacheDataDontLoad,
            |_| panic!("returnCacheDataDontLoad must not touch the network"),
        );
        assert!(matches!(missing, Err(NetworkError::Io(_))));
        fixture.finish();
    }

    #[test]
    fn policy_return_cache_data_else_load_serves_stale_data_without_revalidating() {
        let mut fixture = Fixture::spawn(vec![response(
            "200 OK",
            &[("Cache-Control", "max-age=0"), ("ETag", "\"v3\"")],
            "stale-but-usable",
        )]);
        let mut cache = UrlCache::new(DEFAULT_MEMORY_CAPACITY);
        let url = fixture.url("/media");
        cache
            .get_or_fetch(&HttpRequest::get(url.as_str()), local_policy())
            .expect("prime the cache");

        let response = cache
            .get_with_policy(
                &HttpRequest::get(url.as_str()),
                RequestCachePolicy::ReturnCacheDataElseLoad,
                |_| panic!("cached data exists, so the origin must not be contacted"),
            )
            .expect("cached copy is returned");
        assert_eq!(String::from_utf8_lossy(&response.body), "stale-but-usable");
        assert_eq!(fixture.hits(), 1);
        assert_eq!(cache.stats().hits, 1);
        fixture.finish();
    }

    #[test]
    fn policy_reload_revalidating_cache_data_validates_even_when_fresh() {
        let etag = "\"v9\"";
        let mut fixture = Fixture::spawn(vec![
            response(
                "200 OK",
                &[("Cache-Control", "max-age=600"), ("ETag", etag)],
                "steady",
            ),
            response(
                "304 Not Modified",
                &[("ETag", etag), ("Cache-Control", "max-age=600")],
                "",
            ),
        ]);
        let mut cache = UrlCache::new(DEFAULT_MEMORY_CAPACITY);
        let url = fixture.url("/profile");
        cache
            .get_or_fetch(&HttpRequest::get(url.as_str()), local_policy())
            .expect("prime the cache");

        let response = cache
            .get_with_policy(
                &HttpRequest::get(url.as_str()),
                RequestCachePolicy::ReloadRevalidatingCacheData,
                |request| super::super::execute_http(request, local_policy()),
            )
            .expect("revalidating load succeeds");
        assert_eq!(String::from_utf8_lossy(&response.body), "steady");
        assert_eq!(
            fixture.hits(),
            2,
            "a fresh entry is still validated by this policy"
        );
        assert_eq!(cache.stats().revalidations, 1);
        let seen = fixture.seen.lock().unwrap();
        assert!(
            seen[1].contains("If-None-Match: \"v9\""),
            "expected a conditional request, saw {:?}",
            seen[1]
        );
        drop(seen);
        fixture.finish();
    }

    #[test]
    fn policy_reload_ignoring_local_and_remote_asks_intermediaries_to_revalidate() {
        let mut fixture = Fixture::spawn(vec![
            response("200 OK", &[("Cache-Control", "max-age=60")], "before"),
            response("200 OK", &[("Cache-Control", "max-age=60")], "after"),
        ]);
        let mut cache = UrlCache::new(DEFAULT_MEMORY_CAPACITY);
        let url = fixture.url("/news");
        cache
            .get_or_fetch(&HttpRequest::get(url.as_str()), local_policy())
            .expect("prime the cache");

        let response = cache
            .get_with_policy(
                &HttpRequest::get(url.as_str()),
                RequestCachePolicy::ReloadIgnoringLocalAndRemoteCacheData,
                |request| super::super::execute_http(request, local_policy()),
            )
            .expect("reload succeeds");
        assert_eq!(String::from_utf8_lossy(&response.body), "after");
        let seen = fixture.seen.lock().unwrap();
        assert!(
            seen[1]
                .to_ascii_lowercase()
                .contains("cache-control: no-cache"),
            "expected Cache-Control: no-cache on the wire, saw {:?}",
            seen[1]
        );
        assert!(seen[1].to_ascii_lowercase().contains("pragma: no-cache"));
        drop(seen);
        fixture.finish();
    }
}
