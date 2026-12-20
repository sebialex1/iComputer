//! HTTP Basic authentication, modelled on Foundation's `NSURLProtectionSpace`.
//!
//! Foundation turns a `401` into an `NSURLAuthenticationChallenge`: the
//! `NSURLSessionDelegate` is handed a protection space (host, port, protocol,
//! realm, `NSURLAuthenticationMethod*`) and answers with an `NSURLCredential`.
//! This module is the host-side model of that exchange:
//!
//! - [`parse_www_authenticate`] reads the challenge(s) from a `401`;
//! - [`ProtectionSpace`] describes the space being challenged, exactly as
//!   Foundation groups credentials (origin + realm + proxy flag + method);
//! - [`CredentialStore`] holds user/password pairs per protection space;
//! - [`plan_basic_auth`] answers "would a credential satisfy this challenge?";
//! - [`execute_with_basic_auth`] drives the one allowed retry end to end.
//!
//! Only `Basic` is answered here (RFC 7617). Digest, NTLM and client
//! certificates are parsed far enough to be recognised and then left alone.
//!
//! Secrets never leave this module: [`Credential`] and [`BasicAuthPlan`] have
//! redacting `Debug` impls and nothing here logs a header value or a password.

use super::{HttpRequest, HttpResponse, NetworkError, NetworkPolicy, ParsedUrl};

/// Foundation's constant for HTTP Basic challenges.
pub const AUTHENTICATION_METHOD_HTTP_BASIC: &str = "NSURLAuthenticationMethodHTTPBasic";
/// Foundation's constant for HTTP Digest challenges (recognised, not answered).
pub const AUTHENTICATION_METHOD_HTTP_DIGEST: &str = "NSURLAuthenticationMethodHTTPDigest";
/// Foundation's constant for "whatever the protocol defaults to"; also what an
/// unrecognised challenge scheme reports.
pub const AUTHENTICATION_METHOD_DEFAULT: &str = "NSURLAuthenticationMethodDefault";

// ------------------------------------------------------------ challenges

/// One `WWW-Authenticate` challenge: a scheme plus its auth-params.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Challenge {
    /// Scheme as sent by the server, lowercased (`"basic"`, `"digest"`).
    pub scheme: String,
    /// The `realm` auth-param, if the server supplied one.
    pub realm: Option<String>,
    /// Every auth-param in wire order, names lowercased, values unquoted.
    pub parameters: Vec<(String, String)>,
}

impl Challenge {
    /// Is this the HTTP Basic scheme (`bAsIc`, `Basic`, ...)?
    pub fn is_basic(&self) -> bool {
        self.scheme.eq_ignore_ascii_case("basic")
    }

    /// The optional `charset` auth-param. RFC 7617 allows only `UTF-8`;
    /// credentials here are always UTF-8, which is a valid choice whether or
    /// not the server asked for it.
    pub fn charset(&self) -> Option<&str> {
        self.parameters
            .iter()
            .find(|(name, _)| name == "charset")
            .map(|(_, value)| value.as_str())
    }

    /// The Foundation authentication method this challenge maps to.
    ///
    /// A scheme this host does not implement is reported as
    /// `NSURLAuthenticationMethodDefault`, never as Basic: a caller must not
    /// answer a challenge it did not recognise.
    pub fn authentication_method(&self) -> &'static str {
        if self.is_basic() {
            AUTHENTICATION_METHOD_HTTP_BASIC
        } else if self.scheme.eq_ignore_ascii_case("digest") {
            AUTHENTICATION_METHOD_HTTP_DIGEST
        } else {
            AUTHENTICATION_METHOD_DEFAULT
        }
    }
}

/// Parses a `WWW-Authenticate` header value into its challenges.
///
/// Handles several challenges in one header (`Digest realm="a", Basic
/// realm="b"`), quoted values containing commas, backslash escapes, and
/// case-insensitive scheme names. Malformed input never panics: unparseable
/// auth-params are skipped and an unterminated quoted value runs to end of
/// input. Only `Basic` detection is guaranteed; token68 schemes (Digest, NTLM)
/// are recognised by name, not by their parameters.
pub fn parse_www_authenticate(value: &str) -> Vec<Challenge> {
    let mut challenges: Vec<Challenge> = Vec::new();
    for element in split_challenges(value) {
        let element = element.trim();
        if element.is_empty() {
            continue;
        }
        let (head, rest) = match element.find(char::is_whitespace) {
            Some(at) => (&element[..at], element[at..].trim_start()),
            None => (element, ""),
        };
        // A leading `name=` is an auth-param belonging to the challenge before
        // it; a bare token starts a new challenge.
        if head.contains('=') {
            if let (Some(current), Some((name, value))) = (challenges.last_mut(), parse_param(head))
            {
                current.parameters.push((name, value));
            }
            continue;
        }
        let mut challenge = Challenge {
            scheme: head.to_ascii_lowercase(),
            realm: None,
            parameters: Vec::new(),
        };
        if !rest.is_empty() {
            for param in split_challenges(rest) {
                if let Some((name, value)) = parse_param(param.trim()) {
                    if name == "realm" && challenge.realm.is_none() {
                        challenge.realm = Some(value.clone());
                    }
                    challenge.parameters.push((name, value));
                }
            }
        }
        challenges.push(challenge);
    }
    challenges
}

/// Splits at commas that are not inside a quoted string.
fn split_challenges(value: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if quoted => {
                current.push(ch);
                escaped = true;
            }
            '"' => {
                quoted = !quoted;
                current.push(ch);
            }
            ',' if !quoted => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    parts.push(current);
    parts
}

/// Parses `name=value` or `name="quoted value"`; names are lowercased.
fn parse_param(text: &str) -> Option<(String, String)> {
    let (name, raw) = text.split_once('=')?;
    let name = name.trim().to_ascii_lowercase();
    if name.is_empty() {
        return None;
    }
    let raw = raw.trim();
    let value = if let Some(body) = raw.strip_prefix('"') {
        let mut out = String::new();
        let mut escaped = false;
        for ch in body.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        if raw.is_empty() {
            // An unquoted auth-param value is a `token`, which is 1*char:
            // `realm=` with nothing after it is malformed, not an empty realm.
            return None;
        }
        raw.to_string()
    };
    Some((name, value))
}

// -------------------------------------------------------- protection space

/// The host-side equivalent of `NSURLProtectionSpace`.
///
/// Credentials are grouped by exactly these fields, so two challenges that
/// differ in realm or port do not share a credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectionSpace {
    host: String,
    port: u16,
    protocol: String,
    realm: Option<String>,
    authentication_method: String,
    is_proxy: bool,
    is_secure: bool,
}

impl ProtectionSpace {
    pub fn new(
        host: impl Into<String>,
        port: u16,
        protocol: impl Into<String>,
        realm: Option<String>,
        authentication_method: impl Into<String>,
    ) -> Self {
        let protocol = protocol.into().to_ascii_lowercase();
        let is_secure = protocol == "https";
        Self {
            host: host.into(),
            port,
            protocol,
            realm,
            authentication_method: authentication_method.into(),
            is_proxy: false,
            is_secure,
        }
    }

    /// Builds the space a `Basic` challenge on `url` describes.
    ///
    /// Returns `None` when the URL is not a mediated `http`/`https` URL.
    pub fn for_basic_challenge(url: &str, realm: Option<&str>) -> Option<Self> {
        let parsed = ParsedUrl::parse(url).ok()?;
        Some(Self::new(
            parsed.host,
            parsed.port,
            parsed.scheme,
            realm.map(str::to_owned),
            AUTHENTICATION_METHOD_HTTP_BASIC,
        ))
    }

    pub fn host(&self) -> &str {
        &self.host
    }
    pub fn port(&self) -> u16 {
        self.port
    }
    /// `"http"` or `"https"`.
    pub fn protocol(&self) -> &str {
        &self.protocol
    }
    pub fn realm(&self) -> Option<&str> {
        self.realm.as_deref()
    }
    pub fn authentication_method(&self) -> &str {
        &self.authentication_method
    }
    pub fn is_proxy(&self) -> bool {
        self.is_proxy
    }
    pub fn is_secure(&self) -> bool {
        self.is_secure
    }
    /// Foundation's `URLProtectionSpace.receivesCredentialSecurely`: true for
    /// HTTPS, where the credential is not exposed on the wire.
    pub fn receives_credential_securely(&self) -> bool {
        self.is_secure
    }
    /// Marks this space as a proxy challenge (`NSURLProtectionSpace.isProxy`).
    pub fn set_proxy(&mut self, is_proxy: bool) {
        self.is_proxy = is_proxy;
    }

    /// Does a credential stored for `self` satisfy a challenge in `other`?
    ///
    /// The origin (host case-insensitively, port, protocol), proxy flag and
    /// authentication method must match. A stored space without a realm is a
    /// wildcard for that origin, which is how Foundation treats a default
    /// credential.
    pub fn covers(&self, other: &ProtectionSpace) -> bool {
        self.host.eq_ignore_ascii_case(&other.host)
            && self.port == other.port
            && self.protocol.eq_ignore_ascii_case(&other.protocol)
            && self.is_proxy == other.is_proxy
            && self
                .authentication_method
                .eq_ignore_ascii_case(&other.authentication_method)
            && match (&self.realm, &other.realm) {
                (None, _) => true,
                (Some(a), Some(b)) => a == b,
                (Some(_), None) => false,
            }
    }
}

// ------------------------------------------------------------- credential

/// Why a user/password pair cannot be used as an HTTP Basic credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialError {
    /// RFC 7617 forbids `:` in the user-id.
    UserContainsColon,
    /// A control character would let a value break out of the header.
    ControlCharacter,
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UserContainsColon => write!(f, "basic auth user-id must not contain ':'"),
            Self::ControlCharacter => {
                write!(f, "basic auth fields must not contain control characters")
            }
        }
    }
}
impl std::error::Error for CredentialError {}

/// An `NSURLCredential` of type `URLCredentialPersistenceForSession` holding a
/// user name and password. `Debug` never prints the password.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    user: String,
    password: String,
}

impl Credential {
    pub fn new(
        user: impl Into<String>,
        password: impl Into<String>,
    ) -> Result<Self, CredentialError> {
        let user = user.into();
        let password = password.into();
        if user.contains(':') {
            return Err(CredentialError::UserContainsColon);
        }
        if user.chars().chain(password.chars()).any(has_control) {
            return Err(CredentialError::ControlCharacter);
        }
        Ok(Self { user, password })
    }

    pub fn user(&self) -> &str {
        &self.user
    }
    pub fn password(&self) -> &str {
        &self.password
    }

    /// The `Authorization` header value this credential produces.
    pub fn authorization_value(&self) -> String {
        let pair = format!("{}:{}", self.user, self.password);
        format!("Basic {}", base64_encode(pair.as_bytes()))
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("user", &self.user)
            .field("password", &"<redacted>")
            .finish()
    }
}

fn has_control(ch: char) -> bool {
    ch.is_control() || ch == '\0'
}

// ---------------------------------------------------------------- storage

#[derive(Debug)]
struct StoredCredential {
    space: ProtectionSpace,
    credential: Credential,
}

/// The host-side `NSURLCredentialStorage` subset: credentials per space.
///
/// Lookup prefers an exact realm match and falls back to a realm-less entry for
/// the same origin. The store is plain data; the session layer owns it and is
/// responsible for whatever locking its threading model needs.
#[derive(Debug, Default)]
pub struct CredentialStore {
    entries: Vec<StoredCredential>,
}

impl CredentialStore {
    /// Empty store. `const` so the session layer can hold one in a `static`
    /// (for example `static AUTH: Mutex<CredentialStore> = Mutex::new(CredentialStore::new())`).
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Stores a credential, replacing any credential for the same space.
    pub fn insert(&mut self, space: ProtectionSpace, credential: Credential) {
        if let Some(existing) = self.entries.iter_mut().find(|entry| entry.space == space) {
            existing.credential = credential;
            return;
        }
        self.entries.push(StoredCredential { space, credential });
    }

    /// Finds the credential that answers a challenge in `space`.
    pub fn credential_for(&self, space: &ProtectionSpace) -> Option<&Credential> {
        let mut wildcard = None;
        for entry in &self.entries {
            if !entry.space.covers(space) {
                continue;
            }
            if entry.space.realm.is_some() {
                return Some(&entry.credential);
            }
            wildcard.get_or_insert(&entry.credential);
        }
        wildcard
    }

    /// Removes the credential for an exact space; `true` if one was stored.
    pub fn remove(&mut self, space: &ProtectionSpace) -> bool {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.space != *space);
        self.entries.len() != before
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

// ------------------------------------------------------------- decision

/// A ready-to-send answer to a Basic challenge. `Debug` redacts the header.
#[derive(Clone)]
pub struct BasicAuthPlan {
    protection_space: ProtectionSpace,
    header_value: String,
}

impl BasicAuthPlan {
    /// The space being answered (the state a delegate would pass on).
    pub fn protection_space(&self) -> &ProtectionSpace {
        &self.protection_space
    }
    /// The `Authorization` header value to send with the retry.
    pub fn authorization_value(&self) -> &str {
        &self.header_value
    }
}

impl std::fmt::Debug for BasicAuthPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BasicAuthPlan")
            .field("protection_space", &self.protection_space)
            .field("authorization", &"<redacted>")
            .finish()
    }
}

/// Decides how to answer `response`, the result of a request to `request_url`.
///
/// Returns `Some` only when the response is a `401` carrying a `Basic`
/// challenge, the URL parses, and the store holds a credential for that
/// protection space. Everything else is a decline, which is what Foundation
/// does when the delegate supplies no credential.
pub fn plan_basic_auth(
    response: &HttpResponse,
    request_url: &str,
    store: &CredentialStore,
) -> Option<BasicAuthPlan> {
    if response.status_code != 401 {
        return None;
    }
    let header = response.headers.get("www-authenticate")?;
    let challenge = parse_www_authenticate(header)
        .into_iter()
        .find(|challenge| challenge.is_basic())?;
    let space = ProtectionSpace::for_basic_challenge(request_url, challenge.realm.as_deref())?;
    let credential = store.credential_for(&space)?;
    Some(BasicAuthPlan {
        header_value: credential.authorization_value(),
        protection_space: space,
    })
}

/// Executes `req`, answering at most one Basic challenge from `store`.
///
/// The retry carries an `Authorization` header built from the stored
/// credential. A caller-supplied `Authorization` header is never overwritten,
/// and a second `401` is returned as-is: no loop, no guessing.
///
/// Redirect note: like every mediated request, a retry that itself gets a
/// `3xx` follows the redirect with the header attached, so a cross-origin
/// redirect would forward the credential. Callers that need per-hop stripping
/// must issue the retry themselves with [`plan_basic_auth`].
pub fn execute_with_basic_auth(
    req: &HttpRequest,
    policy: NetworkPolicy,
    store: &CredentialStore,
) -> Result<HttpResponse, NetworkError> {
    let first = super::execute_http(req, policy)?;
    if req
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
    {
        return Ok(first);
    }
    let Some(plan) = plan_basic_auth(&first, &req.url, store) else {
        return Ok(first);
    };
    let space = plan.protection_space();
    eprintln!(
        "[net:auth] answering {} challenge (secure={}, realm={})",
        space.authentication_method(),
        space.is_secure(),
        if space.realm().is_some() {
            "present"
        } else {
            "none"
        },
    );
    let mut retry = req.clone();
    retry.headers.push((
        "Authorization".into(),
        plan.authorization_value().to_owned(),
    ));
    super::execute_http(&retry, policy)
}

// ----------------------------------------------------------------- base64

/// Standard base64 with padding (RFC 4648 §4), the encoding RFC 7617 uses.
pub fn base64_encode(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(triple >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 0x3f] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(triple >> 6) as usize & 0x3f] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[triple as usize & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    fn response(status: u16, headers: &[(&str, &str)]) -> HttpResponse {
        let mut map = std::collections::HashMap::new();
        for (name, value) in headers {
            map.insert(name.to_ascii_lowercase(), value.to_string());
        }
        HttpResponse {
            status_code: status,
            headers: map,
            body: Vec::new(),
        }
    }

    #[test]
    fn base64_matches_rfc4648_and_rfc7617_vectors() {
        let vectors = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (input, expected) in vectors {
            assert_eq!(base64_encode(input.as_bytes()), expected, "{input:?}");
        }
        // RFC 7617 §2 example: user "Aladdin", password "open sesame".
        let credential = Credential::new("Aladdin", "open sesame").unwrap();
        assert_eq!(
            credential.authorization_value(),
            "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        );
    }

    #[test]
    fn parses_basic_challenge_with_quoted_realm() {
        let challenges = parse_www_authenticate("Basic realm=\"Fake Realm\"");
        assert_eq!(
            challenges,
            vec![Challenge {
                scheme: "basic".into(),
                realm: Some("Fake Realm".into()),
                parameters: vec![("realm".into(), "Fake Realm".into())],
            }]
        );
        assert!(challenges[0].is_basic());
        assert_eq!(
            challenges[0].authentication_method(),
            AUTHENTICATION_METHOD_HTTP_BASIC
        );
        // Scheme name is case-insensitive, no realm is not an error.
        let bare = parse_www_authenticate("bAsIc");
        assert!(bare[0].is_basic());
        assert_eq!(bare[0].realm, None);
        // Escaped quote and comma inside the quoted value.
        let tricky = parse_www_authenticate("Basic realm=\"a\\\"b, c\"");
        assert_eq!(tricky[0].realm.as_deref(), Some("a\"b, c"));
    }

    #[test]
    fn parses_multiple_challenges_in_one_header() {
        let challenges = parse_www_authenticate(
            "Digest realm=\"digest realm\", nonce=\"abc\", Basic realm=\"second\"",
        );
        assert_eq!(challenges.len(), 2);
        assert_eq!(challenges[0].scheme, "digest");
        assert_eq!(challenges[0].realm.as_deref(), Some("digest realm"));
        assert_eq!(challenges[0].parameters.len(), 2);
        assert!(challenges[1].is_basic());
        assert_eq!(challenges[1].realm.as_deref(), Some("second"));
        // Unknown schemes are not Basic and report the default method, so a
        // caller can never mistake them for something it can answer.
        let negotiate = parse_www_authenticate("Negotiate");
        assert!(!negotiate[0].is_basic());
        assert_eq!(
            negotiate[0].authentication_method(),
            AUTHENTICATION_METHOD_DEFAULT
        );
        assert_eq!(
            parse_www_authenticate("Digest realm=\"d\"")[0].authentication_method(),
            AUTHENTICATION_METHOD_HTTP_DIGEST
        );
        // A `charset` param is exposed, not guessed at.
        assert_eq!(
            parse_www_authenticate("Basic realm=\"foo\", charset=\"UTF-8\"")[0].charset(),
            Some("UTF-8")
        );

        // Malformed input must not panic and yields no Basic challenge.
        for junk in ["", ",", "realm=\"orphan\"", "=x", "\"unterminated"] {
            let parsed = parse_www_authenticate(junk);
            assert!(
                !parsed.iter().any(|challenge| challenge.is_basic()),
                "{junk:?}"
            );
        }
        // A malformed auth-param drops the param, not the challenge: the
        // scheme is still recognised so the caller can decline knowingly.
        let truncated = parse_www_authenticate("Basic realm=");
        assert_eq!(truncated.len(), 1);
        assert!(truncated[0].is_basic());
        assert_eq!(truncated[0].realm, None);
        // An explicitly empty quoted realm is legal and distinct from no realm.
        let empty = parse_www_authenticate("Basic realm=\"\"");
        assert_eq!(empty[0].realm.as_deref(), Some(""));
    }

    #[test]
    fn rejects_credentials_that_would_corrupt_the_header() {
        assert_eq!(
            Credential::new("ali:ce", "secret").unwrap_err(),
            CredentialError::UserContainsColon
        );
        assert_eq!(
            Credential::new("alice", "sec\r\nX-Evil: 1").unwrap_err(),
            CredentialError::ControlCharacter
        );
        assert_eq!(
            Credential::new("ali\nce", "secret").unwrap_err(),
            CredentialError::ControlCharacter
        );
        // Empty password is legal; Debug must not leak it.
        let credential = Credential::new("alice", "").unwrap();
        assert_eq!(credential.password(), "");
        let debug = format!("{credential:?}");
        assert!(debug.contains("<redacted>"), "{debug}");
        let secret = Credential::new("alice", "hunter2").unwrap();
        assert!(!format!("{secret:?}").contains("hunter2"));
    }

    #[test]
    fn store_can_live_in_a_static_for_the_session_layer() {
        static SHARED: std::sync::Mutex<CredentialStore> =
            std::sync::Mutex::new(CredentialStore::new());
        let space =
            ProtectionSpace::for_basic_challenge("https://example.com/", Some("r")).unwrap();
        SHARED
            .lock()
            .unwrap()
            .insert(space.clone(), Credential::new("a", "b").unwrap());
        assert!(SHARED.lock().unwrap().credential_for(&space).is_some());
    }

    #[test]
    fn store_matches_origin_and_realm() {
        let mut store = CredentialStore::new();
        let space =
            ProtectionSpace::for_basic_challenge("https://example.com/private", Some("Members"))
                .unwrap();
        store.insert(space.clone(), Credential::new("alice", "secret").unwrap());

        // Same origin, same realm (host case-insensitive) -> found.
        let hit =
            ProtectionSpace::for_basic_challenge("https://EXAMPLE.com/x", Some("Members")).unwrap();
        assert!(store.credential_for(&hit).is_some());
        // Different realm, port, scheme or method -> not found.
        let other_realm =
            ProtectionSpace::for_basic_challenge("https://example.com/x", Some("Other")).unwrap();
        assert!(store.credential_for(&other_realm).is_none());
        let other_port = ProtectionSpace::new(
            "example.com",
            8443,
            "https",
            Some("Members".into()),
            AUTHENTICATION_METHOD_HTTP_BASIC,
        );
        assert!(store.credential_for(&other_port).is_none());
        let other_scheme =
            ProtectionSpace::for_basic_challenge("http://example.com/x", Some("Members")).unwrap();
        assert!(store.credential_for(&other_scheme).is_none());
        let mut proxy = space.clone();
        proxy.set_proxy(true);
        assert!(store.credential_for(&proxy).is_none());

        // A realm-less entry is a wildcard for its origin, but an exact realm
        // entry wins over it.
        let mut store = CredentialStore::new();
        let wildcard = ProtectionSpace::for_basic_challenge("https://example.com/", None).unwrap();
        store.insert(wildcard, Credential::new("fallback", "p1").unwrap());
        assert_eq!(
            store.credential_for(&hit).map(Credential::user),
            Some("fallback")
        );
        store.insert(space.clone(), Credential::new("exact", "p2").unwrap());
        assert_eq!(
            store.credential_for(&hit).map(Credential::user),
            Some("exact")
        );
        assert_eq!(store.len(), 2);
        assert!(store.remove(&space));
        assert!(!store.remove(&space));
    }

    #[test]
    fn plan_requires_401_basic_challenge_and_credential() {
        let mut store = CredentialStore::new();
        let space =
            ProtectionSpace::for_basic_challenge("https://example.com/private", Some("Members"))
                .unwrap();
        store.insert(space, Credential::new("alice", "secret").unwrap());

        let challenge = response(401, &[("www-authenticate", "Basic realm=\"Members\"")]);
        let plan = plan_basic_auth(&challenge, "https://example.com/private", &store)
            .expect("basic challenge with a stored credential is answered");
        assert_eq!(plan.protection_space().realm(), Some("Members"));
        assert_eq!(plan.authorization_value(), "Basic YWxpY2U6c2VjcmV0");
        assert!(format!("{plan:?}").contains("<redacted>"));

        // 200, no challenge header, digest-only, and unknown realm: decline.
        assert!(plan_basic_auth(&response(200, &[]), "https://example.com/", &store).is_none());
        assert!(plan_basic_auth(&response(401, &[]), "https://example.com/", &store).is_none());
        let digest = response(401, &[("www-authenticate", "Digest realm=\"Members\"")]);
        assert!(plan_basic_auth(&digest, "https://example.com/", &store).is_none());
        let other_realm = response(401, &[("www-authenticate", "Basic realm=\"Elsewhere\"")]);
        assert!(plan_basic_auth(&other_realm, "https://example.com/", &store).is_none());
        // No stored credential at all: decline rather than send an empty one.
        let empty = CredentialStore::new();
        assert!(plan_basic_auth(&challenge, "https://example.com/private", &empty).is_none());
    }

    // ------------------------------------------------ end-to-end fixtures

    /// Serves `requests` responses from `handler`, then exits when the client
    /// opens and closes one extra connection. Returns the port and a counter of
    /// real requests served.
    fn spawn_server(
        handler: fn(&str) -> String,
    ) -> (u16, Arc<AtomicUsize>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&count);
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 1024];
                loop {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            raw.extend_from_slice(&buf[..n]);
                            if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                if raw.is_empty() {
                    break; // sentinel connection
                }
                counted.fetch_add(1, Ordering::SeqCst);
                let text = String::from_utf8_lossy(&raw).to_ascii_lowercase();
                let _ = stream.write_all(handler(&text).as_bytes());
            }
        });
        (port, count, handle)
    }

    fn guarded(text: &str) -> String {
        if text.contains("authorization: basic ywxpy2u6c2vjcmv0") {
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string()
        } else {
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"Fixture\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string()
        }
    }

    fn stop(port: u16, handle: std::thread::JoinHandle<()>) {
        let _ = TcpStream::connect(("127.0.0.1", port));
        let _ = handle.join();
    }

    #[test]
    fn answers_basic_challenge_end_to_end_over_a_socket() {
        let (port, count, handle) = spawn_server(guarded);
        let url = format!("http://127.0.0.1:{port}/private");
        let mut store = CredentialStore::new();
        let space = ProtectionSpace::for_basic_challenge(&url, Some("Fixture")).unwrap();
        store.insert(space, Credential::new("alice", "secret").unwrap());

        let request = HttpRequest::get(url);
        let policy = NetworkPolicy {
            allow_local_network: true,
        };
        let resp = execute_with_basic_auth(&request, policy, &store).unwrap();
        assert_eq!(resp.status_code, 200);
        assert_eq!(String::from_utf8_lossy(&resp.body), "ok");
        // One 401, one authorized retry.
        assert_eq!(count.load(Ordering::SeqCst), 2);
        stop(port, handle);
    }

    #[test]
    fn wrong_password_is_retried_once_and_401_is_returned() {
        let (port, count, handle) = spawn_server(guarded);
        let url = format!("http://127.0.0.1:{port}/private");
        let mut store = CredentialStore::new();
        let space = ProtectionSpace::for_basic_challenge(&url, Some("Fixture")).unwrap();
        store.insert(space, Credential::new("alice", "wrong").unwrap());

        let request = HttpRequest::get(url);
        let policy = NetworkPolicy {
            allow_local_network: true,
        };
        let resp = execute_with_basic_auth(&request, policy, &store).unwrap();
        assert_eq!(resp.status_code, 401);
        assert_eq!(count.load(Ordering::SeqCst), 2, "exactly one retry");
        stop(port, handle);
    }

    #[test]
    fn caller_supplied_authorization_header_is_never_replaced() {
        let (port, count, handle) = spawn_server(guarded);
        let url = format!("http://127.0.0.1:{port}/private");
        let mut store = CredentialStore::new();
        let space = ProtectionSpace::for_basic_challenge(&url, Some("Fixture")).unwrap();
        store.insert(space, Credential::new("alice", "secret").unwrap());

        let mut request = HttpRequest::get(url);
        request
            .headers
            .push(("Authorization".into(), "Basic bm90OnRoZQ==".into()));
        let policy = NetworkPolicy {
            allow_local_network: true,
        };
        let resp = execute_with_basic_auth(&request, policy, &store).unwrap();
        assert_eq!(resp.status_code, 401);
        assert_eq!(count.load(Ordering::SeqCst), 1, "no retry after 401");
        stop(port, handle);
    }

    /// Real-host check: `httpbin.org` requires `alice:secret` and sends
    /// `WWW-Authenticate: Basic realm="Fake Realm"` on the 401. It speaks plain
    /// HTTP as well as HTTPS, so this exercises the whole mediated client
    /// (policy, DNS, TCP, HTTP/1.1 encode, response parse) against a host that
    /// is not ours. Ignored by default because the suite must pass offline; run
    /// with `--ignored real_host_basic_auth_challenge`.
    #[test]
    #[ignore = "needs network access to httpbin.org"]
    fn real_host_basic_auth_challenge() {
        let url = "http://httpbin.org/basic-auth/alice/secret";
        let mut store = CredentialStore::new();
        let space = ProtectionSpace::for_basic_challenge(url, Some("Fake Realm")).unwrap();
        store.insert(space, Credential::new("alice", "secret").unwrap());
        let policy = NetworkPolicy::default(); // public host: default deny is fine

        let mut anonymous = HttpRequest::get(url);
        anonymous.timeout_secs = 20;
        let first = execute_with_basic_auth(&anonymous, policy, &CredentialStore::new()).unwrap();
        assert_eq!(first.status_code, 401, "server should challenge");
        let header = first
            .headers
            .get("www-authenticate")
            .expect("challenge header");
        assert!(
            parse_www_authenticate(header)
                .iter()
                .any(|challenge| challenge.is_basic()),
            "expected a Basic challenge, got {header:?}"
        );

        let authorized = execute_with_basic_auth(&anonymous, policy, &store).unwrap();
        assert_eq!(authorized.status_code, 200);
        let body = String::from_utf8_lossy(&authorized.body).to_string();
        assert!(body.contains("\"authenticated\": true"), "{body}");
    }

    /// Pins a second limitation, measured: the mediated response keeps headers
    /// in a single-value map, so a server that offers several
    /// `WWW-Authenticate` header fields leaves only the last one visible. A
    /// `Basic` challenge sent before a `Negotiate` challenge is therefore
    /// invisible and the credential is not offered.
    ///
    /// Combination in one field (`Digest realm="a", Basic realm="b"`) is
    /// handled correctly, as `parses_multiple_challenges_in_one_header` shows;
    /// only repeated header fields are lost. Fixing that needs multi-value
    /// response headers in the mediated client (`HttpResponse.headers`).
    #[test]
    #[ignore = "documents a known limitation; enable to reproduce"]
    fn repeated_www_authenticate_fields_hide_an_earlier_basic_challenge() {
        fn two_challenges(_text: &str) -> String {
            "HTTP/1.1 401 Unauthorized\r\n\
             WWW-Authenticate: Basic realm=\"Fixture\"\r\n\
             WWW-Authenticate: Negotiate\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string()
        }
        let (port, count, handle) = spawn_server(two_challenges);
        let url = format!("http://127.0.0.1:{port}/private");
        let mut store = CredentialStore::new();
        let space = ProtectionSpace::for_basic_challenge(&url, Some("Fixture")).unwrap();
        store.insert(space, Credential::new("alice", "secret").unwrap());
        let policy = NetworkPolicy {
            allow_local_network: true,
        };
        let resp = execute_with_basic_auth(&HttpRequest::get(url), policy, &store).unwrap();
        assert_eq!(resp.status_code, 401);
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "only the last WWW-Authenticate field survives parsing, so no retry happens"
        );
        stop(port, handle);
    }

    /// Pins the documented redirect caveat with measured behaviour: the retry
    /// goes through the mediated client, which re-sends the caller's headers on
    /// every redirect hop, so a `302` answered to the authorized retry forwards
    /// `Authorization` to the redirect target even when that is another origin.
    ///
    /// This asserts current behaviour, not desired behaviour. Ignored so it
    /// cannot fail the suite; delete it (and strip `Authorization` per hop in
    /// the mediated client) when per-hop credential scoping lands.
    #[test]
    #[ignore = "documents a known limitation; enable to reproduce"]
    fn retry_after_401_forwards_authorization_across_a_redirect() {
        static TARGET: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
        static FIRST_HITS: AtomicUsize = AtomicUsize::new(0);

        // Origin A: 401 on the anonymous request, then a 302 to origin B.
        fn bounce(text: &str) -> String {
            if text.contains("authorization: basic") {
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{}/protected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    TARGET.get().unwrap()
                )
            } else {
                FIRST_HITS.fetch_add(1, Ordering::SeqCst);
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"Fixture\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string()
            }
        }
        // Origin B: reports whether the forwarded request carried the header.
        fn observe(text: &str) -> String {
            let saw = text.contains("authorization: basic");
            let body = format!("auth={}", if saw { "yes" } else { "no" });
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        }

        let (target, target_hits, target_handle) = spawn_server(observe);
        TARGET.set(target).unwrap();
        let (origin, origin_hits, origin_handle) = spawn_server(bounce);

        let url = format!("http://127.0.0.1:{origin}/private");
        let mut store = CredentialStore::new();
        let space = ProtectionSpace::for_basic_challenge(&url, Some("Fixture")).unwrap();
        store.insert(space, Credential::new("alice", "secret").unwrap());
        let policy = NetworkPolicy {
            allow_local_network: true,
        };
        let resp = execute_with_basic_auth(&HttpRequest::get(url), policy, &store).unwrap();

        assert_eq!(resp.status_code, 200);
        assert_eq!(origin_hits.load(Ordering::SeqCst), 2);
        assert_eq!(target_hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            String::from_utf8_lossy(&resp.body),
            "auth=yes",
            "the mediated client forwards Authorization across the redirect"
        );
        stop(origin, origin_handle);
        stop(target, target_handle);
    }
}
