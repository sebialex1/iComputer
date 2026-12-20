//! HTTP cookie jar for the mediated host network stack.
//!
//! The guest side of `NSHTTPCookieStorage` only ever sees strings; all policy
//! (domain/path/secure matching, expiry, persistence) lives here so the ObjC
//! bridge cannot invent behaviour of its own.
//!
//! Behaviour follows RFC 6265 for the parts a network client needs:
//!
//! - `Set-Cookie` parsing, including `Domain`, `Path`, `Expires`, `Max-Age`,
//!   `Secure` and `HttpOnly`; unknown attributes are ignored.
//! - A cookie with a `Domain` attribute is only accepted when the request host
//!   domain-matches it, so a host cannot set cookies for somebody else.
//! - Expiry: `Max-Age` wins over `Expires`; an already-expired cookie deletes
//!   the stored entry instead of creating one.
//! - Replay: only cookies whose domain, path, secure flag and expiry match the
//!   request are sent, ordered by descending path length then creation time.
//! - Persistence: non-session cookies round-trip through a small line-based
//!   file written atomically (temp file + rename). Session cookies are kept in
//!   memory only, matching `NSHTTPCookie` session behaviour.
//!
//! Deliberate limits, recorded so nobody assumes more than is implemented:
//!
//! - No public-suffix list: a cookie with `Domain=com` would be accepted from
//!   `example.com` because it domain-matches. Callers only reach hosts that the
//!   network policy already authorised, but this is weaker than a browser.
//! - Redirect hops are executed inside [`super::execute_http`] without a cookie
//!   hook, so cookies set by an intermediate redirect response are not replayed
//!   to the next hop. The final response's cookies are stored. A per-hop hook in
//!   the transport is requested in the agent log.
//! - [`super::HttpResponse::headers`] is a map, so two `Set-Cookie` header lines
//!   with the same name collapse before they reach this module. Use
//!   [`CookieStore::store_header_lines`] where the raw lines are still available.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use super::{HttpRequest, HttpResponse, NetworkError, NetworkPolicy, ParsedUrl};

/// Seconds since the Unix epoch.
pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// One stored cookie. Fields mirror `NSHTTPCookie`'s properties.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCookie {
    pub name: String,
    pub value: String,
    /// Lower-cased host or domain, never with a leading dot.
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    /// `true` when the cookie came from a host-only `Set-Cookie` (no `Domain`).
    pub host_only: bool,
    /// `None` for session cookies (no `Expires`/`Max-Age`).
    pub expires_unix: Option<u64>,
    pub created_unix: u64,
}

impl StoredCookie {
    pub fn is_expired(&self, now: u64) -> bool {
        self.expires_unix.is_some_and(|expires| expires <= now)
    }

    fn matches(&self, host: &str, request_path: &str, https: bool, now: u64) -> bool {
        if self.is_expired(now) {
            return false;
        }
        if self.secure && !https {
            return false;
        }
        domain_matches(host, &self.domain, self.host_only) && path_matches(request_path, &self.path)
    }

    fn persistence_flags(&self) -> String {
        let mut flags = String::with_capacity(3);
        if self.host_only {
            flags.push('h');
        }
        if self.secure {
            flags.push('s');
        }
        if self.http_only {
            flags.push('i');
        }
        flags
    }
}

/// `NSHTTPCookieAcceptPolicy`: which cookies a `Set-Cookie` may introduce.
///
/// Apple documents `.always` as the default for `NSHTTPCookieStorage`
/// (`cookieAcceptPolicy`), while `URLSessionConfiguration.httpCookieAcceptPolicy`
/// defaults to `.onlyFromMainDocumentDomain`; the guest decides which object it
/// is configuring, so the store takes the policy as an explicit setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CookieAcceptPolicy {
    /// Accept every cookie (the `NSHTTPCookieStorage` default).
    #[default]
    Always,
    /// Reject every `Set-Cookie`.
    Never,
    /// Accept only cookies that belong to the main document's domain.
    OnlyFromMainDocumentDomain,
}

/// Cookie jar keyed by `(name, domain, path)` like RFC 6265 §5.3.
#[derive(Debug, Default)]
pub struct CookieStore {
    cookies: BTreeMap<(String, String, String), StoredCookie>,
    /// Where non-session cookies are persisted. `None` keeps everything in memory.
    path: Option<PathBuf>,
    dirty: bool,
    accept_policy: CookieAcceptPolicy,
}

impl CookieStore {
    /// In-memory jar (session only).
    pub fn new() -> Self {
        Self::default()
    }

    /// In-memory jar that persists non-session cookies to `path` on
    /// [`CookieStore::flush`]. A missing file is an empty jar, not an error.
    pub fn at(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let path = path.into();
        let mut store = Self {
            cookies: BTreeMap::new(),
            path: Some(path.clone()),
            dirty: false,
            accept_policy: CookieAcceptPolicy::default(),
        };
        store.load_into()?;
        Ok(store)
    }

    /// Number of stored cookies, including expired-but-not-yet-pruned ones.
    pub fn len(&self) -> usize {
        self.cookies.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cookies.is_empty()
    }

    pub fn clear(&mut self) {
        if !self.cookies.is_empty() {
            self.cookies.clear();
            self.dirty = true;
        }
    }

    pub fn accept_policy(&self) -> CookieAcceptPolicy {
        self.accept_policy
    }

    pub fn set_accept_policy(&mut self, policy: CookieAcceptPolicy) {
        self.accept_policy = policy;
    }

    /// Every stored cookie, in `(name, domain, path)` order. Used by the
    /// `NSHTTPCookieStorage` bridge to enumerate cookies.
    pub fn cookies(&self) -> impl Iterator<Item = &StoredCookie> {
        self.cookies.values()
    }

    /// Removes expired cookies, returning how many were dropped.
    pub fn prune_expired(&mut self, now: u64) -> usize {
        let before = self.cookies.len();
        self.cookies.retain(|_, cookie| !cookie.is_expired(now));
        let removed = before - self.cookies.len();
        if removed > 0 {
            self.dirty = true;
        }
        removed
    }

    /// Deletes one cookie by name/domain/path. Returns whether it existed.
    pub fn delete(&mut self, name: &str, domain: &str, path: &str) -> bool {
        let key = (
            name.to_string(),
            domain.trim_start_matches('.').to_ascii_lowercase(),
            path.to_string(),
        );
        let removed = self.cookies.remove(&key).is_some();
        if removed {
            self.dirty = true;
        }
        removed
    }

    /// Parses one `Set-Cookie` header line received from `request_url` and
    /// applies it to the jar. `now` is injected so expiry behaviour is testable.
    pub fn store_set_cookie(&mut self, request_url: &str, header: &str, now: u64) -> bool {
        self.store_set_cookie_with_main_document(request_url, header, None, now)
    }

    /// Like [`CookieStore::store_set_cookie`] but applies
    /// `NSHTTPCookieAcceptPolicy.onlyFromMainDocumentDomain` against the URL of
    /// the main document. Pass `None` when there is no main document, which the
    /// policy then treats as "not from the main document".
    pub fn store_set_cookie_with_main_document(
        &mut self,
        request_url: &str,
        header: &str,
        main_document_url: Option<&str>,
        now: u64,
    ) -> bool {
        let Ok(url) = ParsedUrl::parse(request_url) else {
            return false;
        };
        let main_domain = main_document_url
            .and_then(|raw| ParsedUrl::parse(raw).ok())
            .map(|parsed| parsed.host.to_ascii_lowercase());
        let host = url.host.to_ascii_lowercase();
        let request_path = if url.path.is_empty() {
            "/".to_string()
        } else {
            url.path.clone()
        };
        let https = url.scheme.eq_ignore_ascii_case("https");
        let policy = self.accept_policy;
        if policy == CookieAcceptPolicy::Never {
            return false;
        }
        if policy == CookieAcceptPolicy::OnlyFromMainDocumentDomain {
            let Some(main_host) = main_domain else {
                return false;
            };
            // The cookie must be one the main document itself could have set,
            // i.e. its domain covers the main document host. Cookies whose
            // domain cannot cover the main document are third-party cookies and
            // are refused. The request-host check below still applies, so a
            // foreign response cannot claim a first-party domain.
            let cookie_domain = ParsedSetCookie::parse(header)
                .and_then(|cookie| cookie.domain)
                .map(|raw| raw.trim_start_matches('.').to_ascii_lowercase())
                .unwrap_or_else(|| host.clone());
            if cookie_domain != main_host && !domain_matches(&main_host, &cookie_domain, false) {
                return false;
            }
        }
        self.store_parsed_set_cookie(&host, &request_path, https, header, now)
    }

    /// Stores every `Set-Cookie` line present in `headers`. Keeps each line
    /// separate, so this is the lossless path for multi-cookie responses.
    pub fn store_header_lines(
        &mut self,
        request_url: &str,
        headers: &[(String, String)],
        now: u64,
    ) -> usize {
        let Ok(url) = ParsedUrl::parse(request_url) else {
            return 0;
        };
        let host = url.host.to_ascii_lowercase();
        let request_path = if url.path.is_empty() {
            "/".to_string()
        } else {
            url.path.clone()
        };
        let https = url.scheme.eq_ignore_ascii_case("https");
        headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
            .filter(|(_, value)| {
                self.store_parsed_set_cookie(&host, &request_path, https, value, now)
            })
            .count()
    }

    /// Stores the cookies from a mediated HTTP response. The response headers
    /// map keeps only one value per name, so a multi-`Set-Cookie` response loses
    /// all but one line here; prefer [`CookieStore::store_header_lines`] when
    /// the raw lines are still available.
    pub fn store_response(
        &mut self,
        request_url: &str,
        response: &HttpResponse,
        now: u64,
    ) -> usize {
        let lines: Vec<(String, String)> = response
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        self.store_header_lines(request_url, &lines, now)
    }

    /// `Cookie` header value for a request, or an empty string when no cookie
    /// matches. Ordering follows RFC 6265 §5.4: longer paths first.
    pub fn cookie_header(&self, request_url: &str, now: u64) -> String {
        let Ok(url) = ParsedUrl::parse(request_url) else {
            return String::new();
        };
        let host = url.host.to_ascii_lowercase();
        let request_path = if url.path.is_empty() {
            "/".to_string()
        } else {
            url.path.clone()
        };
        let https = url.scheme.eq_ignore_ascii_case("https");

        let mut matching: Vec<&StoredCookie> = self
            .cookies
            .values()
            .filter(|cookie| cookie.matches(&host, &request_path, https, now))
            .collect();
        matching.sort_by(|a, b| {
            b.path
                .len()
                .cmp(&a.path.len())
                .then(a.created_unix.cmp(&b.created_unix))
                .then(a.name.cmp(&b.name))
        });
        let mut out = String::new();
        for cookie in matching {
            if !out.is_empty() {
                out.push_str("; ");
            }
            out.push_str(&cookie.name);
            out.push('=');
            out.push_str(&cookie.value);
        }
        out
    }

    /// Parsed-host/path entry point, also used by the `NSHTTPCookieStorage`
    /// bridge when it already has a split URL.
    pub fn store_parsed_set_cookie(
        &mut self,
        host: &str,
        request_path: &str,
        https: bool,
        header: &str,
        now: u64,
    ) -> bool {
        if self.accept_policy == CookieAcceptPolicy::Never {
            return false;
        }
        let Some(parsed) = ParsedSetCookie::parse(header) else {
            return false;
        };
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        let request_path = if request_path.is_empty() {
            "/"
        } else {
            request_path
        };

        // Domain handling (RFC 6265 §5.3 step 6).
        let (domain, host_only) = match parsed.domain.as_deref() {
            Some(raw) => {
                let candidate = raw.trim_start_matches('.').to_ascii_lowercase();
                if candidate.is_empty() {
                    return false;
                }
                if !domain_matches(&host, &candidate, false) {
                    return false;
                }
                (candidate, false)
            }
            None => (host.clone(), true),
        };
        // A Secure cookie cannot come from a plaintext connection.
        if parsed.secure && !https {
            return false;
        }

        let path = match parsed.path.as_deref() {
            Some(p) if p.starts_with('/') => p.to_string(),
            _ => default_path(request_path),
        };

        let key = (parsed.name.clone(), domain.clone(), path.clone());

        // Expired or deleted cookie: remove any stored entry, store nothing.
        let expires_unix = parsed.expiry(now);
        if expires_unix.is_some_and(|expires| expires <= now) || parsed.max_age_is_delete {
            let removed = self.cookies.remove(&key).is_some();
            if removed {
                self.dirty = true;
            }
            return removed;
        }

        let cookie = StoredCookie {
            name: parsed.name,
            value: parsed.value,
            domain,
            path,
            secure: parsed.secure,
            http_only: parsed.http_only,
            host_only,
            expires_unix,
            created_unix: now,
        };
        let replaced = self.cookies.insert(key, cookie).is_some();
        self.dirty = true;
        let _ = replaced;
        true
    }

    /// Writes non-session cookies to the backing file, if any. No-op when
    /// nothing changed or the jar is memory-only.
    pub fn flush(&mut self) -> std::io::Result<()> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        if !self.dirty {
            return Ok(());
        }
        let mut body = String::from("# wineglass cookie jar v1\n");
        for cookie in self.cookies.values() {
            let Some(expires) = cookie.expires_unix else {
                continue; // session cookies are not persisted
            };
            body.push_str("v1\t");
            body.push_str(&escape(&cookie.name));
            body.push('\t');
            body.push_str(&escape(&cookie.value));
            body.push('\t');
            body.push_str(&escape(&cookie.domain));
            body.push('\t');
            body.push_str(&escape(&cookie.path));
            body.push('\t');
            body.push_str(&cookie.persistence_flags());
            body.push('\t');
            body.push_str(&cookie.created_unix.to_string());
            body.push('\t');
            body.push_str(&expires.to_string());
            body.push('\n');
        }
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let tmp = path.with_extension("tmp");
        {
            let mut file = fs::File::create(&tmp)?;
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&tmp, &path)?;
        self.dirty = false;
        Ok(())
    }

    fn load_into(&mut self) -> std::io::Result<()> {
        let Some(path) = self.path.clone() else {
            return Ok(());
        };
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for line in text.lines() {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() != 8 || fields[0] != "v1" {
                continue;
            }
            let Ok(created_unix) = fields[6].parse::<u64>() else {
                continue;
            };
            let Ok(expires_unix) = fields[7].parse::<u64>() else {
                continue;
            };
            let cookie = StoredCookie {
                name: unescape(fields[1]),
                value: unescape(fields[2]),
                domain: unescape(fields[3]).to_ascii_lowercase(),
                path: unescape(fields[4]),
                host_only: fields[5].contains('h'),
                secure: fields[5].contains('s'),
                http_only: fields[5].contains('i'),
                expires_unix: Some(expires_unix),
                created_unix,
            };
            if cookie.name.is_empty() || cookie.domain.is_empty() {
                continue;
            }
            self.cookies.insert(
                (
                    cookie.name.clone(),
                    cookie.domain.clone(),
                    cookie.path.clone(),
                ),
                cookie,
            );
        }
        Ok(())
    }
}

/// Executes a mediated request with cookies: replays the matching `Cookie`
/// header, then stores whatever the response sets.
///
/// The caller's own `Cookie` header always wins; the jar is only consulted when
/// the request does not already carry one, so guest code that sets cookies
/// explicitly keeps full control.
pub fn execute_with_cookies(
    store: &mut CookieStore,
    request: &HttpRequest,
    policy: NetworkPolicy,
) -> Result<HttpResponse, NetworkError> {
    let now = now_unix();
    let has_cookie_header = request
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("cookie"));

    let mut request = request.clone();
    let mut replayed = 0usize;
    if !has_cookie_header {
        let header = store.cookie_header(&request.url, now);
        if !header.is_empty() {
            replayed = header.split("; ").count();
            request.headers.push(("Cookie".to_string(), header));
        }
    }

    let response = super::execute_http(&request, policy)?;
    let stored = store.store_response(&request.url, &response, now);
    if stored > 0 {
        if let Err(error) = store.flush() {
            eprintln!("[wineglass:cookie] persist failed: {}", error.kind());
        }
    }
    eprintln!(
        "[wineglass:cookie] jar={} replayed={} stored={}",
        store.len(),
        replayed,
        stored
    );
    Ok(response)
}

/// Cookie header a guest request would carry, for `NSHTTPCookieStorage`
/// `cookiesForURL:` style lookups. Never logs or exposes the values itself.
pub fn cookie_header_for_url(store: &CookieStore, url: &str) -> String {
    store.cookie_header(url, now_unix())
}

// ---------------------------------------------------------------- parsing

struct ParsedSetCookie {
    name: String,
    value: String,
    domain: Option<String>,
    path: Option<String>,
    secure: bool,
    http_only: bool,
    expires_unix: Option<u64>,
    max_age: Option<i64>,
    max_age_is_delete: bool,
}

impl ParsedSetCookie {
    fn parse(header: &str) -> Option<Self> {
        let mut parts = header.split(';');
        let pair = parts.next()?;
        let (name, value) = pair.split_once('=')?;
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        let mut cookie = Self {
            name: name.to_string(),
            value: value.trim().to_string(),
            domain: None,
            path: None,
            secure: false,
            http_only: false,
            expires_unix: None,
            max_age: None,
            max_age_is_delete: false,
        };
        for attribute in parts {
            let attribute = attribute.trim();
            if attribute.is_empty() {
                continue;
            }
            let (key, value) = match attribute.split_once('=') {
                Some((key, value)) => (key.trim(), Some(value.trim())),
                None => (attribute, None),
            };
            if key.eq_ignore_ascii_case("domain") {
                if let Some(value) = value {
                    if !value.is_empty() {
                        cookie.domain = Some(value.to_string());
                    }
                }
            } else if key.eq_ignore_ascii_case("path") {
                if let Some(value) = value {
                    cookie.path = Some(value.to_string());
                }
            } else if key.eq_ignore_ascii_case("secure") {
                cookie.secure = true;
            } else if key.eq_ignore_ascii_case("httponly") {
                cookie.http_only = true;
            } else if key.eq_ignore_ascii_case("max-age") {
                if let Some(value) = value {
                    if let Ok(seconds) = value.parse::<i64>() {
                        if seconds <= 0 {
                            cookie.max_age_is_delete = true;
                            cookie.max_age = None;
                        } else {
                            cookie.max_age_is_delete = false;
                            cookie.max_age = Some(seconds);
                        }
                    }
                }
            } else if key.eq_ignore_ascii_case("expires") {
                if let Some(value) = value {
                    if let Some(unix) = parse_http_date(value) {
                        cookie.expires_unix = Some(unix);
                    }
                }
            }
        }
        Some(cookie)
    }

    fn expiry(&self, now: u64) -> Option<u64> {
        if self.max_age_is_delete {
            return Some(now.saturating_sub(1));
        }
        if let Some(seconds) = self.max_age {
            let seconds = seconds.max(0) as u64;
            return Some(now.saturating_add(seconds));
        }
        self.expires_unix
    }
}

fn default_path(request_path: &str) -> String {
    if !request_path.starts_with('/') {
        return "/".to_string();
    }
    match request_path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(index) => request_path[..index].to_string(),
    }
}

fn domain_matches(host: &str, domain: &str, host_only: bool) -> bool {
    let host = host.to_ascii_lowercase();
    let domain = domain.to_ascii_lowercase();
    if host == domain {
        return true;
    }
    if host_only || domain.is_empty() {
        return false;
    }
    if is_ip_literal(&host) || is_ip_literal(&domain) {
        return false;
    }
    host.len() > domain.len()
        && host.ends_with(&domain)
        && host.as_bytes()[host.len() - domain.len() - 1] == b'.'
}

fn path_matches(request_path: &str, cookie_path: &str) -> bool {
    if request_path == cookie_path {
        return true;
    }
    if !request_path.starts_with(cookie_path) {
        return false;
    }
    cookie_path.ends_with('/') || request_path.as_bytes().get(cookie_path.len()) == Some(&b'/')
}

fn is_ip_literal(host: &str) -> bool {
    host.parse::<std::net::IpAddr>().is_ok()
}

/// RFC 6265 §5.1.1 IMF-fixdate, plus the two older date shapes still seen in
/// the wild (RFC 850 and asctime). Unparseable dates yield `None`, which the
/// caller treats as a session cookie.
fn parse_http_date(value: &str) -> Option<u64> {
    let cleaned = value.replace(',', " ").replace('-', " ");
    let tokens: Vec<&str> = cleaned.split_whitespace().collect();
    let mut day = None;
    let mut month = None;
    let mut year = None;
    let mut time = None;
    for token in tokens {
        if token.contains(':') {
            time = Some(token);
        } else if token.len() == 3 && month.is_none() && !token.chars().all(|c| c.is_ascii_digit())
        {
            month = month_from(token);
        } else if token.chars().all(|c| c.is_ascii_digit()) {
            if token.len() >= 4 {
                year = Some(token);
            } else if day.is_none() {
                day = Some(token);
            } else if year.is_none() {
                year = Some(token);
            }
        }
    }
    let (day, month, year, time) = (day?, month?, year?, time?);
    let day: u32 = day.parse().ok()?;
    let mut year: i64 = year.parse().ok()?;
    if year < 100 {
        year += if year >= 70 { 1900 } else { 2000 };
    }
    let mut clock = time.split(':');
    let hour: u32 = clock.next()?.parse().ok()?;
    let minute: u32 = clock.next()?.parse().ok()?;
    let second: u32 = clock.next()?.parse().ok()?;
    if day == 0 || day > 31 || hour > 23 || minute > 59 || second > 60 || year < 1970 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    Some(days as u64 * 86_400 + (hour as u64) * 3_600 + (minute as u64) * 60 + second as u64)
}

fn month_from(token: &str) -> Option<u32> {
    let month = match token.to_ascii_lowercase().as_str() {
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
    Some(month)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = if month > 2 { month - 3 } else { month + 9 } as i64;
    let day_of_year = (153 * shifted_month + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'%' => out.push_str("%25"),
            b'\t' => out.push_str("%09"),
            b'\n' => out.push_str("%0A"),
            b'\r' => out.push_str("%0D"),
            0x20..=0x7e => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn unescape(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &value[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    const NOW: u64 = 1_700_000_000; // 2023-11-14T22:13:20Z

    fn serve_once(listener: &TcpListener, reply: &'static str) -> std::thread::JoinHandle<String> {
        let (mut socket, _) = listener.accept().unwrap();
        let mut buf = [0u8; 2048];
        let read = socket.read(&mut buf).unwrap();
        let request = String::from_utf8_lossy(&buf[..read]).into_owned();
        socket.write_all(reply.as_bytes()).unwrap();
        std::thread::spawn(move || request)
    }

    #[test]
    fn parses_set_cookie_attributes() {
        let cookie = ParsedSetCookie::parse(
            "sid=abc123; Domain=.Example.COM; Path=/app; Secure; HttpOnly; Max-Age=3600",
        )
        .unwrap();
        assert_eq!(cookie.name, "sid");
        assert_eq!(cookie.value, "abc123");
        assert_eq!(cookie.domain.as_deref(), Some(".Example.COM"));
        assert_eq!(cookie.path.as_deref(), Some("/app"));
        assert!(cookie.secure);
        assert!(cookie.http_only);
        assert_eq!(cookie.expiry(NOW), Some(NOW + 3600));
    }

    #[test]
    fn parses_imf_fixdate_expiry() {
        // 2023-11-14T22:13:20Z is NOW; one day later must be NOW + 86400.
        assert_eq!(
            parse_http_date("Wed, 15 Nov 2023 22:13:20 GMT"),
            Some(NOW + 86_400)
        );
        assert_eq!(parse_http_date("garbage"), None);
        assert_eq!(parse_http_date("Wed, 01 Jan 1970 00:00:00 GMT"), Some(0));
    }

    #[test]
    fn rejects_cookie_for_foreign_domain() {
        let mut store = CookieStore::new();
        assert!(!store.store_set_cookie(
            "https://app.example.com/login",
            "sid=1; Domain=evil.example.net; Path=/",
            NOW
        ));
        assert_eq!(store.len(), 0);
        assert!(store.store_set_cookie(
            "https://app.example.com/login",
            "sid=1; Domain=example.com; Path=/",
            NOW
        ));
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn matches_domain_path_and_secure_rules() {
        let mut store = CookieStore::new();
        store.store_set_cookie("https://app.example.com/a/b", "root=1; Path=/", NOW);
        store.store_set_cookie("https://app.example.com/a/b", "scoped=2; Path=/a", NOW);
        store.store_set_cookie("https://app.example.com/a/b", "sess=3", NOW); // default path /a
        store.store_set_cookie("https://app.example.com/a/b", "s=4; Path=/; Secure", NOW);

        // Longer paths come first, then creation order.
        assert_eq!(
            store.cookie_header("https://app.example.com/a/b/c", NOW),
            "scoped=2; sess=3; root=1; s=4"
        );
        // Sibling path /ab is not under /a.
        assert_eq!(
            store.cookie_header("https://app.example.com/ab", NOW),
            "root=1; s=4"
        );
        // Secure cookies are not replayed over plaintext.
        assert_eq!(
            store.cookie_header("http://app.example.com/a", NOW),
            "scoped=2; sess=3; root=1"
        );
        // Host-only cookies stay on the exact host.
        assert_eq!(store.cookie_header("https://other.example.com/a", NOW), "");
    }

    #[test]
    fn expired_and_deleted_cookies_groom_the_jar() {
        let mut store = CookieStore::new();
        store.store_set_cookie("https://example.com/", "keep=1; Path=/", NOW);
        store.store_set_cookie("https://example.com/", "gone=2; Path=/", NOW);
        // Max-Age=0 deletes the entry.
        assert!(store.store_set_cookie("https://example.com/", "gone=2; Path=/; Max-Age=0", NOW));
        assert_eq!(store.cookie_header("https://example.com/", NOW), "keep=1");
        // A cookie that already expired is not replayed and is pruned.
        store.store_set_cookie(
            "https://example.com/",
            "old=3; Path=/; Expires=Wed, 01 Jan 2020 00:00:00 GMT",
            NOW,
        );
        assert_eq!(store.cookie_header("https://example.com/", NOW), "keep=1");
        assert_eq!(store.prune_expired(NOW), 0);
        store.store_set_cookie("https://example.com/", "short=4; Path=/; Max-Age=10", NOW);
        assert_eq!(
            store.cookie_header("https://example.com/", NOW),
            "keep=1; short=4"
        );
        assert_eq!(
            store.cookie_header("https://example.com/", NOW + 11),
            "keep=1"
        );
        assert_eq!(store.prune_expired(NOW + 11), 1);
    }

    #[test]
    fn persists_non_session_cookies_across_reload() {
        let dir = std::env::temp_dir().join(format!(
            "wineglass-cookie-test-{}-{}",
            std::process::id(),
            NOW
        ));
        let path = dir.join("jar.txt");
        {
            let mut store = CookieStore::at(&path).unwrap();
            assert!(store.is_empty());
            store.store_set_cookie(
                "https://example.com/login",
                "sid=pe%rcent; Path=/; Domain=example.com; Secure; HttpOnly; Max-Age=86400",
                NOW,
            );
            store.store_set_cookie("https://example.com/login", "session=1; Path=/", NOW);
            store.flush().unwrap();
        }
        let reloaded = CookieStore::at(&path).unwrap();
        // Session cookie is memory-only; the persistent one survives with its
        // flags and value intact (including the literal percent sign).
        assert_eq!(reloaded.len(), 1);
        let cookie = reloaded.cookies().next().unwrap();
        assert_eq!(cookie.name, "sid");
        assert_eq!(cookie.value, "pe%rcent");
        assert!(cookie.secure);
        assert!(cookie.http_only);
        assert!(!cookie.host_only);
        assert_eq!(cookie.expires_unix, Some(NOW + 86_400));
        assert_eq!(
            reloaded.cookie_header("https://example.com/app", NOW + 10),
            "sid=pe%rcent"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn applies_nshttpcookieaccept_policy() {
        let mut store = CookieStore::new();
        // Default matches NSHTTPCookieStorage: accept everything.
        assert_eq!(store.accept_policy(), CookieAcceptPolicy::Always);
        assert!(store.store_set_cookie("https://example.com/", "a=1; Path=/", NOW));

        store.set_accept_policy(CookieAcceptPolicy::Never);
        assert!(!store.store_set_cookie("https://example.com/", "b=2; Path=/", NOW));
        assert_eq!(store.len(), 1);

        store.set_accept_policy(CookieAcceptPolicy::OnlyFromMainDocumentDomain);
        // No main document at all: not "from the main document".
        assert!(!store.store_set_cookie("https://example.com/", "c=3; Path=/", NOW));
        // Same registrable domain as the main document: accepted.
        assert!(store.store_set_cookie_with_main_document(
            "https://app.example.com/x",
            "d=4; Path=/; Domain=example.com",
            Some("https://www.example.com/page"),
            NOW
        ));
        // Third-party host: rejected.
        assert!(!store.store_set_cookie_with_main_document(
            "https://tracker.example.net/x",
            "e=5; Path=/",
            Some("https://www.example.com/page"),
            NOW
        ));
        // A third-party cookie claiming the main document's domain is rejected.
        assert!(!store.store_set_cookie_with_main_document(
            "https://tracker.example.net/x",
            "f=6; Path=/; Domain=example.com",
            Some("https://www.example.com/page"),
            NOW
        ));
    }

    #[test]
    fn stores_each_set_cookie_header_line() {
        let mut store = CookieStore::new();
        let headers = vec![
            ("Set-Cookie".to_string(), "a=1; Path=/".to_string()),
            ("set-cookie".to_string(), "b=2; Path=/app".to_string()),
            ("Content-Type".to_string(), "text/plain".to_string()),
        ];
        assert_eq!(
            store.store_header_lines("https://example.com/app/x", &headers, NOW),
            2
        );
        assert_eq!(
            store.cookie_header("https://example.com/app/y", NOW),
            "b=2; a=1"
        );
        // The collapsed map path keeps only one line, which is why callers with
        // raw header lines should prefer store_header_lines.
        let response = HttpResponse {
            status_code: 200,
            headers: std::collections::HashMap::from([(
                "set-cookie".to_string(),
                "only=1; Path=/".to_string(),
            )]),
            body: Vec::new(),
        };
        assert_eq!(
            store.store_response("https://example.com/", &response, NOW),
            1
        );
    }

    #[test]
    fn parses_legacy_cookie_dates() {
        // RFC 850 and asctime shapes still appear in the wild; both are days
        // after 2023-11-14T22:13:20Z (NOW).
        assert_eq!(
            parse_http_date("Wednesday, 15-Nov-23 22:13:20 GMT"),
            Some(NOW + 86_400)
        );
        assert_eq!(
            parse_http_date("Wed Nov 15 22:13:20 2023"),
            Some(NOW + 86_400)
        );
        // Two-digit year below 70 means 20xx.
        assert_eq!(
            parse_http_date("Thu, 01 Jan 04 00:00:00 GMT"),
            Some(1_072_915_200)
        );
    }

    #[test]
    fn replays_cookie_to_real_local_host_end_to_end() {
        // A real TCP server on loopback that sets a cookie on the first request
        // and proves the second one carried it back.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");

        let server = std::thread::spawn({
            let base = base.clone();
            move || {
                let request1 = serve_once(
                    &listener,
                    "HTTP/1.1 200 OK\r\nSet-Cookie: sid=abc123; Path=/; HttpOnly\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                )
                .join()
                .unwrap();
                let request2 = serve_once(
                    &listener,
                    "HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nreplayed",
                )
                .join()
                .unwrap();
                (base, request1, request2)
            }
        });

        let mut store = CookieStore::new();
        let policy = NetworkPolicy {
            allow_local_network: true,
        };
        let first = execute_with_cookies(
            &mut store,
            &HttpRequest::get(format!("{base}/login")),
            policy,
        )
        .unwrap();
        assert_eq!(first.status_code, 200);
        assert_eq!(store.len(), 1);

        let second = execute_with_cookies(
            &mut store,
            &HttpRequest::get(format!("{base}/home")),
            policy,
        )
        .unwrap();
        assert_eq!(String::from_utf8_lossy(&second.body), "replayed");

        let (_, request1, request2) = server.join().unwrap();
        assert!(!request1.to_ascii_lowercase().contains("cookie:"));
        assert!(
            request2.contains("Cookie: sid=abc123"),
            "server did not receive the stored cookie: {request2}"
        );
    }

    #[test]
    fn explicit_cookie_header_from_guest_is_not_overridden() {
        let mut store = CookieStore::new();
        store.store_set_cookie("http://127.0.0.1/", "sid=jar; Path=/", NOW);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            serve_once(
                &listener,
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            )
            .join()
            .unwrap()
        });

        let mut request = HttpRequest::get(format!("http://127.0.0.1:{port}/x"));
        request.headers.push(("Cookie".into(), "guest=own".into()));
        let policy = NetworkPolicy {
            allow_local_network: true,
        };
        execute_with_cookies(&mut store, &request, policy).unwrap();
        let seen = server.join().unwrap();
        assert!(
            seen.contains("Cookie: guest=own"),
            "guest header lost: {seen}"
        );
        assert!(
            !seen.contains("sid=jar"),
            "jar overrode guest header: {seen}"
        );
    }
}
