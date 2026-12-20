//! HTTP method policy for the mediated guest transports.
//!
//! The transports in this module tree accept the request method from
//! `NSURLRequest.HTTPMethod` (`setHTTPMethod:`), which guest code controls. Two
//! places needed that input treated as protocol data rather than as an opaque
//! string:
//!
//! * the plaintext transport wrote `format!("{method} {target} HTTP/1.1")`
//!   straight to the socket, so a method containing CR/LF or a space could
//!   inject additional header lines or a second request line;
//! * response parsing had no idea which method produced the response, so a
//!   `HEAD` reply that carried bytes (or a `204`/`304` with a body) exposed
//!   content that HTTP says does not exist.
//!
//! Both are method semantics, so they live here instead of being duplicated in
//! the plaintext and TLS transports.
//!
//! Rules applied (see `Sources` in the agent log):
//! * a method is an RFC 9112 `token` and is case-sensitive; the transports
//!   canonicalise to upper case, matching the Foundation layer, which already
//!   upper-cases `setHTTPMethod:` values;
//! * a response to `HEAD` never has content, and neither do `1xx`, `204` or
//!   `304` responses (RFC 9110 section 6.4.1);
//! * content in a `HEAD` request has no defined semantics, so it is refused
//!   rather than silently dropped;
//! * `303` redirects re-target the request with `GET`, except that `HEAD`
//!   stays `HEAD`; `301`/`302` turn `POST` into `GET`; `307`/`308` keep the
//!   method (RFC 9110 sections 15.4.2 to 15.4.8).

use std::fmt;

/// Longest method accepted. Every method in the IANA registry plus the common
/// WebDAV verbs (`PROPPATCH` is 9) fits; the limit exists so a guest cannot
/// hand the transport an unbounded request line.
pub const MAX_METHOD_BYTES: usize = 16;

/// Why a method string could not be turned into a [`MethodPlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodError {
    /// No method was supplied.
    Empty,
    /// Longer than [`MAX_METHOD_BYTES`].
    TooLong,
    /// Contains a byte that RFC 9110 `token` does not allow.
    InvalidByte(u8),
    /// The method is defined never to carry request content, but a body was
    /// supplied.
    ContentForbidden,
}

impl fmt::Display for MethodError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "empty HTTP method"),
            Self::TooLong => write!(f, "HTTP method longer than {MAX_METHOD_BYTES} bytes"),
            Self::InvalidByte(b) => write!(f, "invalid byte {b:#04x} in HTTP method"),
            Self::ContentForbidden => write!(f, "request content is not allowed for this method"),
        }
    }
}

impl std::error::Error for MethodError {}

/// Semantic class of a request method.
///
/// `Other` keeps the guest's own extension method (for example `PROPFIND`)
/// intact on the wire while still giving the transports the semantics that are
/// defined for the methods below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MethodClass {
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
    Options,
    Trace,
    Connect,
    Other,
}

impl MethodClass {
    fn from_verb(verb: &str) -> Self {
        match verb {
            "GET" => Self::Get,
            "HEAD" => Self::Head,
            "POST" => Self::Post,
            "PUT" => Self::Put,
            "PATCH" => Self::Patch,
            "DELETE" => Self::Delete,
            "OPTIONS" => Self::Options,
            "TRACE" => Self::Trace,
            "CONNECT" => Self::Connect,
            _ => Self::Other,
        }
    }

    /// Whether a response to this method can carry content when the status
    /// code allows one. `HEAD` never does.
    pub fn expects_response_content(self) -> bool {
        self != Self::Head
    }

    /// Canonical verb for the classified methods, used when a redirect
    /// re-targets the request. `Other` has no single spelling, so it returns
    /// `None` and the caller keeps the guest's own verb.
    pub fn canonical_verb(self) -> Option<&'static str> {
        Some(match self {
            Self::Get => "GET",
            Self::Head => "HEAD",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Options => "OPTIONS",
            Self::Trace => "TRACE",
            Self::Connect => "CONNECT",
            Self::Other => return None,
        })
    }
}

/// Validated method plus the transport-visible consequences of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodPlan {
    /// Canonical upper-case verb, safe to place in a request line.
    pub verb: String,
    pub class: MethodClass,
}

impl MethodPlan {
    /// `HEAD` requests must not carry content: RFC 9110 gives a `HEAD` body no
    /// defined semantics, and the TLS transport already refuses one.
    pub fn forbids_request_content(&self) -> bool {
        self.class == MethodClass::Head
    }

    /// Methods defined to carry request content get an explicit
    /// `Content-Length: 0` when the guest supplied no body, so origins that
    /// answer a length-less `POST`/`PUT`/`PATCH` with `411 Length Required`
    /// still see a well-formed request.
    pub fn wants_content_length_zero(&self) -> bool {
        matches!(
            self.class,
            MethodClass::Post | MethodClass::Put | MethodClass::Patch
        )
    }

    /// Request line for this method. `target` is the origin-form path and query
    /// (or `*` for a server-wide `OPTIONS`); the caller owns target
    /// validation.
    pub fn request_line(&self, target: &str) -> String {
        format!("{} {target} HTTP/1.1", self.verb)
    }
}

/// RFC 9110 `token` byte (the method grammar is `method = token`).
fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// Validate a guest-supplied method and canonicalise it to upper case.
pub fn normalize(input: &str) -> Result<String, MethodError> {
    if input.is_empty() {
        return Err(MethodError::Empty);
    }
    if input.len() > MAX_METHOD_BYTES {
        return Err(MethodError::TooLong);
    }
    for &b in input.as_bytes() {
        if !is_token_byte(b) {
            return Err(MethodError::InvalidByte(b));
        }
    }
    Ok(input.to_ascii_uppercase())
}

/// Validate the method, apply the request-content rule, and classify it.
pub fn plan(input: &str, body_len: usize) -> Result<MethodPlan, MethodError> {
    let verb = normalize(input)?;
    let plan = MethodPlan {
        class: MethodClass::from_verb(&verb),
        verb,
    };
    if body_len > 0 && plan.forbids_request_content() {
        return Err(MethodError::ContentForbidden);
    }
    Ok(plan)
}

/// Whether a response with `status` to a `HEAD`-style method may carry
/// content. `1xx`, `204` and `304` never do, whatever the method.
pub fn response_has_content(class: MethodClass, status: u16) -> bool {
    if !class.expects_response_content() {
        return false;
    }
    !matches!(status, 100..=199 | 204 | 304)
}

/// Drop content that HTTP says cannot exist on this response.
///
/// Returns `true` when bytes were removed, which is the signal a transport
/// wants for a diagnostic line: it means the origin violated RFC 9110 and the
/// guest is being protected from the difference. Headers are left untouched;
/// a `HEAD` reply legitimately advertises the `Content-Length` a `GET` would
/// have returned.
pub fn sanitize_response_body(class: MethodClass, status: u16, body: &mut Vec<u8>) -> bool {
    if response_has_content(class, status) || body.is_empty() {
        return false;
    }
    body.clear();
    true
}

/// Method to use for the redirect target, or `None` when the method is
/// unchanged.
///
/// `303` sends the client to `GET` but a `HEAD` stays `HEAD`, since the
/// redirect is a retrieval and `HEAD` is still a retrieval (RFC 9110 section
/// 15.4.4). `301`/`302` historically convert `POST` to `GET` (sections 15.4.2
/// and 15.4.3), which is also what the Foundation layer does, so both layers
/// agree. `307`/`308` preserve the method and body.
pub fn redirect_method(class: MethodClass, status: u16) -> Option<MethodClass> {
    match status {
        303 => match class {
            MethodClass::Head => None,
            _ => Some(MethodClass::Get),
        },
        301 | 302 if class == MethodClass::Post => Some(MethodClass::Get),
        _ => None,
    }
}

/// Parse an `Allow` header value into its method list.
///
/// `Allow = #method` (RFC 9110 section 10.2.1): a comma-separated list that may
/// contain empty elements, list extensions are not defined for this field, and
/// tokens are case-sensitive. Entries that are not valid method tokens are
/// skipped rather than failing the whole field, and duplicates are removed
/// while keeping the origin's order.
pub fn parse_allow(value: &str) -> Vec<String> {
    let mut methods: Vec<String> = Vec::new();
    for item in value.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let Ok(method) = normalize(item) else {
            continue;
        };
        if !methods.iter().any(|seen| seen == &method) {
            methods.push(method);
        }
    }
    methods
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalises_case_and_keeps_extension_methods() {
        assert_eq!(normalize("get").unwrap(), "GET");
        assert_eq!(normalize("Head").unwrap(), "HEAD");
        assert_eq!(normalize("OPTIONS").unwrap(), "OPTIONS");
        assert_eq!(normalize("propfind").unwrap(), "PROPFIND");
    }

    #[test]
    fn rejects_empty_oversized_and_non_token_methods() {
        assert_eq!(normalize(""), Err(MethodError::Empty));
        assert_eq!(
            normalize("A".repeat(17).as_str()),
            Err(MethodError::TooLong)
        );
        assert_eq!(normalize("A".repeat(16).as_str()).unwrap(), "A".repeat(16));
        assert_eq!(normalize("GE T"), Err(MethodError::InvalidByte(b' ')));
        assert_eq!(normalize("get\n"), Err(MethodError::InvalidByte(b'\n')));
        assert_eq!(normalize("GET\r\n"), Err(MethodError::InvalidByte(b'\r')));
        assert_eq!(normalize("GÉT"), Err(MethodError::InvalidByte(0xc3)));
        assert_eq!(normalize("GET:HTTP"), Err(MethodError::InvalidByte(b':')));
    }

    #[test]
    fn head_refuses_request_content_but_options_accepts_it() {
        assert_eq!(plan("HEAD", 1), Err(MethodError::ContentForbidden));
        assert_eq!(plan("head", 0).unwrap().verb, "HEAD");
        // OPTIONS may carry content when a Content-Type describes it.
        assert_eq!(plan("OPTIONS", 4).unwrap().class, MethodClass::Options);
        // The zero-length hint only matters when the guest supplied no body;
        // with content the transport sends Content-Length: 4 instead.
        assert_eq!(plan("POST", 4).unwrap().class, MethodClass::Post);
        assert!(plan("POST", 0).unwrap().wants_content_length_zero());
        assert!(plan("PUT", 0).unwrap().wants_content_length_zero());
        assert!(plan("PATCH", 0).unwrap().wants_content_length_zero());
        assert!(!plan("GET", 0).unwrap().wants_content_length_zero());
        assert!(!plan("DELETE", 0).unwrap().wants_content_length_zero());
    }

    #[test]
    fn request_line_uses_canonical_verb_only() {
        let head = plan("head", 0).unwrap();
        assert_eq!(
            head.request_line("/index.html?x=1"),
            "HEAD /index.html?x=1 HTTP/1.1"
        );
        let options = plan("options", 0).unwrap();
        assert_eq!(options.request_line("*"), "OPTIONS * HTTP/1.1");
    }

    #[test]
    fn responses_without_content_are_recognised() {
        assert!(!response_has_content(MethodClass::Head, 200));
        assert!(!response_has_content(MethodClass::Head, 500));
        assert!(response_has_content(MethodClass::Get, 200));
        assert!(response_has_content(MethodClass::Options, 200));
        for status in [204u16, 304] {
            assert!(!response_has_content(MethodClass::Get, status));
            assert!(!response_has_content(MethodClass::Options, status));
        }
        for status in 100u16..=103 {
            assert!(!response_has_content(MethodClass::Post, status));
        }
        assert!(response_has_content(MethodClass::Post, 201));
    }

    #[test]
    fn sanitize_drops_forbidden_content_and_keeps_headers_semantics() {
        let mut body = b"hello".to_vec();
        assert!(sanitize_response_body(MethodClass::Head, 200, &mut body));
        assert!(body.is_empty());

        let mut body = b"hello".to_vec();
        assert!(sanitize_response_body(MethodClass::Get, 204, &mut body));
        assert!(body.is_empty());

        let mut body = b"hello".to_vec();
        assert!(!sanitize_response_body(MethodClass::Get, 200, &mut body));
        assert_eq!(body, b"hello");

        let mut empty: Vec<u8> = Vec::new();
        assert!(!sanitize_response_body(MethodClass::Head, 200, &mut empty));
    }

    #[test]
    fn redirect_method_rules_match_rfc_9110() {
        // 303 re-targets with GET, except HEAD which retrieves too.
        assert_eq!(
            redirect_method(MethodClass::Post, 303),
            Some(MethodClass::Get)
        );
        assert_eq!(
            redirect_method(MethodClass::Put, 303),
            Some(MethodClass::Get)
        );
        assert_eq!(redirect_method(MethodClass::Head, 303), None);
        assert_eq!(
            redirect_method(MethodClass::Get, 303),
            Some(MethodClass::Get)
        );
        // 301/302 convert POST only.
        assert_eq!(
            redirect_method(MethodClass::Post, 301),
            Some(MethodClass::Get)
        );
        assert_eq!(
            redirect_method(MethodClass::Post, 302),
            Some(MethodClass::Get)
        );
        assert_eq!(redirect_method(MethodClass::Put, 302), None);
        assert_eq!(redirect_method(MethodClass::Head, 301), None);
        // 307/308 preserve the method.
        assert_eq!(redirect_method(MethodClass::Post, 307), None);
        assert_eq!(redirect_method(MethodClass::Post, 308), None);
        // Other statuses are not redirects here.
        assert_eq!(redirect_method(MethodClass::Post, 200), None);
    }

    #[test]
    fn canonical_verbs_cover_every_class_but_other() {
        assert_eq!(MethodClass::Get.canonical_verb(), Some("GET"));
        assert_eq!(MethodClass::Head.canonical_verb(), Some("HEAD"));
        assert_eq!(MethodClass::Options.canonical_verb(), Some("OPTIONS"));
        assert_eq!(MethodClass::Patch.canonical_verb(), Some("PATCH"));
        assert_eq!(MethodClass::Other.canonical_verb(), None);
        // Round-trip: a canonical verb classifies back to the same class.
        for class in [
            MethodClass::Get,
            MethodClass::Head,
            MethodClass::Post,
            MethodClass::Put,
            MethodClass::Patch,
            MethodClass::Delete,
            MethodClass::Options,
            MethodClass::Trace,
            MethodClass::Connect,
        ] {
            let verb = class.canonical_verb().unwrap();
            assert_eq!(plan(verb, 0).unwrap().class, class);
        }
    }

    #[test]
    fn allow_header_parsing_is_lenient_about_list_syntax() {
        assert_eq!(
            parse_allow("GET, HEAD, OPTIONS"),
            vec!["GET".to_string(), "HEAD".into(), "OPTIONS".into()]
        );
        assert_eq!(
            parse_allow("get,HEAD,,options,"),
            vec!["GET".to_string(), "HEAD".into(), "OPTIONS".into()]
        );
        // Duplicates and junk entries do not poison the field.
        assert_eq!(
            parse_allow("GET, GET, bad method, PUT"),
            vec!["GET".to_string(), "PUT".into()]
        );
        assert!(parse_allow("").is_empty());
        // Empty Allow means the resource allows no methods, not "all".
        assert!(parse_allow("  ,  ").is_empty());
    }

    /// The transports hand this module the method from `setHTTPMethod:`; the
    /// request line it produces must never contain a line break or a space
    /// beyond the two the format adds, which is what closes the injection hole
    /// in the plaintext transport.
    #[test]
    fn request_line_cannot_be_forged_with_control_bytes() {
        for hostile in [
            "GET\r\nX-Injected: 1",
            "GET /admin HTTP/1.1",
            "GET\t",
            "GET\n",
        ] {
            assert!(normalize(hostile).is_err(), "{hostile:?} must be refused");
        }
        let line = plan("GET", 0).unwrap().request_line("/a");
        assert_eq!(line.matches("\r\n").count(), 0);
        assert_eq!(line.matches(' ').count(), 2);
    }
}
