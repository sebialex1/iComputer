//! Session state in front of the mediated HTTP transport: response cache and
//! cookie jar, in the order a browser uses them.
//!
//! [`super::execute_http`] is stateless: every request is a fresh dial, and no
//! response header outlives the call. Foundation clients expect otherwise —
//! `NSURLSession` caches responses per `NSURLRequestCachePolicy` and carries
//! `NSHTTPCookieStorage` cookies between requests. This module is the single
//! place where that state is applied, so a caller switches one call site and
//! gets both behaviours with the transport itself unchanged.
//!
//! Ordering, and why:
//! - The cache is outermost. A fresh cached GET is answered without a dial, so
//!   no cookie work happens for a response that never leaves memory. A cache
//!   miss or a non-GET falls through to the cookie layer.
//! - Cookies are next, per request, exactly as the guest would experience them:
//!   the jar's matching cookies are added only when the caller did not set a
//!   `Cookie` header itself, and `Set-Cookie` from the response is stored after
//!   the transfer. The layer calls [`super::execute_http`], which is stateless
//!   and redirect-unaware in the cookie sense: cookies set by an intermediate
//!   redirect hop are not replayed on the hop that follows. That limit is the
//!   transport's documented behaviour, not something invented here.
//!
//! Deliberate properties:
//! - State is bounded: the cache evicts to its byte budget and the jar is the
//!   existing cookie store, which prunes expired entries on use.
//! - Both stores sit behind their own mutex, so two guest threads can issue
//!   requests at once. Locks are always taken cache-then-jar, never the reverse,
//!   and a lock left poisoned by an unrelated panic is recovered rather than
//!   propagated: a guest request must not abort because a previous one did.
//! - Nothing here re-validates policy: every fetch goes through
//!   [`super::execute_http`], which is where `NetworkPolicy` is enforced.
//! - The cache lock is held across the transfer of a miss, which serialises
//!   concurrent misses for different URLs. That is the conservative choice: it
//!   keeps one response from being stored twice and keeps conditional
//!   revalidation honest. It is not a throughput path for parallel browsing.
//!
//! [`Session`] is the whole thing as a value, so tests and callers can own an
//! isolated instance. [`execute`] is the process-wide one the guest path uses.

use super::cookie_store::{self, CookieStore};
use super::urlcache::{CacheStats, UrlCache};
use super::{HttpRequest, HttpResponse, NetworkError, NetworkPolicy};
use std::sync::{Mutex, MutexGuard, OnceLock};

/// Byte budget for the process-wide response cache. Small responses dominate a
/// guest app's traffic, and this bounds the whole cache comfortably.
pub const DEFAULT_CACHE_CAPACITY: usize = 8 * 1024 * 1024;

/// Cache plus cookie jar, with the composition described at the module level.
pub struct Session {
    cache: Mutex<UrlCache>,
    jar: Mutex<CookieStore>,
}

impl Default for Session {
    fn default() -> Self {
        Self::new(DEFAULT_CACHE_CAPACITY)
    }
}

impl Session {
    /// Empty cache of `capacity` bytes and an empty in-memory cookie jar.
    pub fn new(capacity: usize) -> Self {
        Self {
            cache: Mutex::new(UrlCache::new(capacity)),
            jar: Mutex::new(CookieStore::new()),
        }
    }

    /// A session whose jar persists non-session cookies to `path`.
    ///
    /// A jar that cannot be opened is not fatal: the session keeps an in-memory
    /// jar, because losing persistence must not take the guest's network down.
    pub fn with_cookie_file(capacity: usize, path: impl Into<std::path::PathBuf>) -> Self {
        let jar = match CookieStore::at(path) {
            Ok(store) => store,
            Err(error) => {
                eprintln!(
                    "[wineglass:cookie] jar unavailable, continuing in memory: {}",
                    error.kind()
                );
                CookieStore::new()
            }
        };
        Self {
            cache: Mutex::new(UrlCache::new(capacity)),
            jar: Mutex::new(jar),
        }
    }

    /// Executes `req` through the cache and the cookie jar.
    pub fn execute(
        &self,
        req: &HttpRequest,
        policy: NetworkPolicy,
    ) -> Result<HttpResponse, NetworkError> {
        let mut cache = lock(&self.cache);
        cache.get_or_fetch_with(req, |request| self.fetch(request, policy))
    }

    /// One request through the cookie layer only, bypassing the cache.
    fn fetch(
        &self,
        req: &HttpRequest,
        policy: NetworkPolicy,
    ) -> Result<HttpResponse, NetworkError> {
        let mut jar = lock(&self.jar);
        cookie_store::execute_with_cookies(&mut jar, req, policy)
    }

    /// Drops every cached response and every stored cookie.
    pub fn clear(&self) {
        lock(&self.cache).clear();
        let mut jar = lock(&self.jar);
        *jar = CookieStore::new();
    }

    /// Counters for a log line or the diagnostics sheet.
    pub fn cache_stats(&self) -> CacheStats {
        lock(&self.cache).stats()
    }

    /// Number of stored cookies, including expired-but-not-yet-pruned ones.
    pub fn cookie_count(&self) -> usize {
        lock(&self.jar).len()
    }

    /// The cookie header this session would send for `url`, for
    /// `NSHTTPCookieStorage cookiesForURL:` style lookups.
    pub fn cookie_header(&self, url: &str) -> String {
        cookie_store::cookie_header_for_url(&lock(&self.jar), url)
    }
}

/// The process-wide session every guest request shares.
pub fn session() -> &'static Session {
    static SESSION: OnceLock<Session> = OnceLock::new();
    SESSION.get_or_init(Session::default)
}

/// Executes a mediated request with the process-wide cache and cookie jar.
///
/// Drop-in for [`super::execute_http`] at a call site that should carry session
/// state; policy, redirects and framing are all the transport's own.
pub fn execute(req: &HttpRequest, policy: NetworkPolicy) -> Result<HttpResponse, NetworkError> {
    session().execute(req, policy)
}

/// `Mutex::lock` without the poison panic.
///
/// A panic while a store was held leaves the data behind the lock intact for
/// these types (no invariant is broken half-way: every mutation is a single
/// map/field write), so recovery is the honest choice over aborting a guest
/// request or silently dropping its cookies.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            eprintln!("[wineglass:net] session state was poisoned, recovered");
            poisoned.into_inner()
        }
    }
}

#[cfg(test)]
mod tests {
    //! Real loopback HTTP, real transport: the composition is measured, not
    //! mocked. The server thread is deliberately detached (no join in a `Drop`):
    //! a failing assertion must fail the test immediately instead of blocking
    //! the suite in `accept`, which is the trap a joined helper falls into.
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    /// A loopback origin answering every connection with one fixed response and
    /// recording each request's `Cookie` header. Serves at most `serves`
    /// connections, then exits.
    struct Server {
        base: String,
        requests: Arc<AtomicUsize>,
        seen_cookies: Arc<Mutex<Vec<String>>>,
    }

    impl Server {
        fn start(serves: usize, response: &'static str) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let base = format!("http://{}", listener.local_addr().expect("local addr"));
            let requests = Arc::new(AtomicUsize::new(0));
            let seen_cookies = Arc::new(Mutex::new(Vec::new()));
            let counter = requests.clone();
            let cookies = seen_cookies.clone();
            thread::spawn(move || {
                for stream in listener.incoming().take(serves) {
                    let Ok(mut stream) = stream else { continue };
                    counter.fetch_add(1, Ordering::SeqCst);
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|window| window == &b"\r\n\r\n"[..]) {
                        match stream.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(read) => head.extend_from_slice(&buf[..read]),
                        }
                    }
                    let text = String::from_utf8_lossy(&head).to_ascii_lowercase();
                    let cookie = text
                        .lines()
                        .find_map(|line| line.strip_prefix("cookie: "))
                        .unwrap_or("")
                        .to_string();
                    cookies.lock().expect("cookie log").push(cookie);
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            });
            Self {
                base,
                requests,
                seen_cookies,
            }
        }

        fn url(&self, path: &str) -> String {
            format!("{}{path}", self.base)
        }

        fn requests(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }

        fn cookies(&self) -> Vec<String> {
            self.seen_cookies.lock().expect("cookie log").clone()
        }
    }

    const LOCAL: NetworkPolicy = NetworkPolicy {
        allow_local_network: true,
    };

    /// Bounded so a transport regression fails the test instead of hanging it.
    fn get(url: String) -> HttpRequest {
        let mut request = HttpRequest::get(url);
        request.timeout_secs = 5;
        request
    }

    /// A 200 with a body, an explicit freshness lifetime and a `Set-Cookie`.
    const CACHEABLE: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: max-age=60\r\nSet-Cookie: sid=abc123; Path=/\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello";

    /// A 200 that must never be stored, so every request reaches the server.
    const UNCACHEABLE: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi";

    /// Same as [`UNCACHEABLE`], plus the `Set-Cookie` the jar is expected to keep.
    const UNCACHEABLE_WITH_COOKIE: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nSet-Cookie: sid=abc123; Path=/\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi";

    #[test]
    fn a_fresh_response_is_served_from_cache_without_a_second_connection() {
        // One connection only: the second GET must not dial at all.
        let server = Server::start(1, CACHEABLE);
        let session = Session::new(DEFAULT_CACHE_CAPACITY);
        let url = server.url("/cached");

        let first = session.execute(&get(url.clone()), LOCAL).expect("first");
        let second = session.execute(&get(url), LOCAL).expect("second");

        assert_eq!(first.body, b"hello");
        assert_eq!(second.body, b"hello");
        assert_eq!(server.requests(), 1, "the cache must answer the repeat");
        assert_eq!(session.cache_stats().hits, 1);
    }

    #[test]
    fn a_set_cookie_is_replayed_on_the_next_request_to_that_host() {
        // Two connections: the second request is uncacheable and must dial.
        let server = Server::start(2, UNCACHEABLE_WITH_COOKIE);
        let session = Session::new(DEFAULT_CACHE_CAPACITY);

        session
            .execute(&get(server.url("/set")), LOCAL)
            .expect("first");
        assert_eq!(session.cookie_count(), 1);

        session
            .execute(&get(server.url("/later")), LOCAL)
            .expect("second");
        let cookies = server.cookies();
        assert_eq!(cookies.len(), 2);
        assert_eq!(cookies[0], "", "nothing to replay before a cookie exists");
        assert_eq!(cookies[1], "sid=abc123");
    }

    #[test]
    fn a_caller_supplied_cookie_header_is_never_replaced() {
        let server = Server::start(2, UNCACHEABLE);
        let session = Session::new(DEFAULT_CACHE_CAPACITY);

        session
            .execute(&get(server.url("/set")), LOCAL)
            .expect("first");

        let mut explicit = get(server.url("/explicit"));
        explicit
            .headers
            .push(("Cookie".to_string(), "mine=1".to_string()));
        session.execute(&explicit, LOCAL).expect("explicit");

        assert_eq!(server.cookies()[1], "mine=1");
    }

    #[test]
    fn clearing_the_session_drops_cached_responses_and_cookies() {
        let server = Server::start(2, CACHEABLE);
        let session = Session::new(DEFAULT_CACHE_CAPACITY);
        let url = server.url("/again");

        session.execute(&get(url.clone()), LOCAL).expect("first");
        session.clear();
        assert_eq!(session.cookie_count(), 0);
        assert_eq!(session.cache_stats().hits, 0);

        // The cache is empty again, so this GET reaches the server.
        session.execute(&get(url), LOCAL).expect("second");
        assert_eq!(server.requests(), 2);
    }

    #[test]
    fn a_blocked_target_is_refused_before_any_connection() {
        // No server: the policy check must reject loopback before dialing.
        let session = Session::new(DEFAULT_CACHE_CAPACITY);
        let error = session
            .execute(
                &get("http://127.0.0.1:9/unreachable".to_string()),
                NetworkPolicy::default(),
            )
            .expect_err("loopback is blocked by default");
        assert!(matches!(error, NetworkError::BlockedByPolicy(_)));
    }
}
