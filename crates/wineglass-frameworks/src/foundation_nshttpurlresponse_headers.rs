//! NSHTTPURLResponse header semantics: status-code descriptions and the
//! designated initializer.
//!
//! The response object produced by a real request already answers
//! `statusCode`, `allHeaderFields` and `valueForHTTPHeaderField:` through the
//! foundation HTTP bridge. What is missing for apps and games that build
//! their own responses (mock sessions, cached offline payloads, Unity's
//! `UnityWebRequest` shim) is the designated initializer
//! `initWithURL:statusCode:HTTPVersion:headerFields:`, the `HTTPVersion`
//! accessor, and `+localizedStringForStatusCode:`.
//!
//! Header dictionaries are case-insensitive for lookup and keep the original
//! spelling for enumeration, matching the documented Cocoa behaviour.

mod engine {
    /// Reason text for a status code, as
    /// `+[NSHTTPURLResponse localizedStringForStatusCode:]` returns it: the
    /// RFC 2616 reason phrase in lower case, with the Foundation-specific
    /// "no error" for 200.
    ///
    /// Only 200 is pinned by observed Foundation output ("Received response
    /// status code: 200, message: no error"); the remaining phrases follow
    /// RFC 2616 section 6.1.1, which the class documentation points at.
    pub fn localized_status(code: i64) -> String {
        let phrase = match code {
            100 => "continue",
            101 => "switching protocols",
            200 => "no error",
            201 => "created",
            202 => "accepted",
            203 => "non-authoritative information",
            204 => "no content",
            205 => "reset content",
            206 => "partial content",
            300 => "multiple choices",
            301 => "moved permanently",
            302 => "found",
            303 => "see other",
            304 => "not modified",
            305 => "use proxy",
            307 => "temporary redirect",
            308 => "permanent redirect",
            400 => "bad request",
            401 => "unauthorized",
            402 => "payment required",
            403 => "forbidden",
            404 => "not found",
            405 => "method not allowed",
            406 => "not acceptable",
            407 => "proxy authentication required",
            408 => "request timeout",
            409 => "conflict",
            410 => "gone",
            411 => "length required",
            412 => "precondition failed",
            413 => "request entity too large",
            414 => "request-uri too long",
            415 => "unsupported media type",
            416 => "requested range not satisfiable",
            417 => "expectation failed",
            500 => "internal server error",
            501 => "not implemented",
            502 => "bad gateway",
            503 => "service unavailable",
            504 => "gateway timeout",
            505 => "http version not supported",
            _ => return format!("http status {code}"),
        };
        phrase.to_string()
    }

    /// Header fields keyed case-insensitively, values kept verbatim. The
    /// first spelling of a repeated name wins, matching what a guest sees
    /// from `allHeaderFields` when a server sends the name twice with
    /// different casing.
    #[derive(Debug, Default, Clone, PartialEq)]
    pub struct HeaderFields {
        entries: Vec<(String, String)>,
    }

    impl HeaderFields {
        pub fn from_pairs(pairs: Vec<(String, String)>) -> Self {
            let mut fields = Self::default();
            for (name, value) in pairs {
                if name.is_empty() {
                    continue;
                }
                if !fields
                    .entries
                    .iter()
                    .any(|(existing, _)| existing.eq_ignore_ascii_case(&name))
                {
                    fields.entries.push((name, value));
                }
            }
            fields
        }

        pub fn len(&self) -> usize {
            self.entries.len()
        }

        pub fn is_empty(&self) -> bool {
            self.entries.is_empty()
        }

        pub fn get(&self, name: &str) -> Option<&str> {
            self.entries
                .iter()
                .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }

        pub fn entries(&self) -> &[(String, String)] {
            &self.entries
        }
    }

    /// The protocol version a response reports. `HTTPVersion` is documented
    /// as a string such as "HTTP/1.1"; a nil or empty version from the
    /// initializer falls back to that value.
    pub fn http_version(value: Option<&str>) -> String {
        match value {
            Some(version) if !version.trim().is_empty() => version.trim().to_string(),
            _ => "HTTP/1.1".to_string(),
        }
    }

    /// Status codes are handed to the initializer as `NSInteger`; negative
    /// values cannot be HTTP status codes and make the initializer fail.
    pub fn valid_status(code: i64) -> bool {
        (100..=599).contains(&code)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn known_status_codes_use_foundation_phrasing() {
            // Pinned by observed Foundation output for a 200.
            assert_eq!(localized_status(200), "no error");
            assert_eq!(localized_status(404), "not found");
            assert_eq!(localized_status(500), "internal server error");
            assert_eq!(localized_status(301), "moved permanently");
            assert_eq!(localized_status(418), "http status 418");
            assert_eq!(localized_status(-1), "http status -1");
        }

        #[test]
        fn header_lookup_ignores_ascii_case_and_keeps_spelling() {
            let fields = HeaderFields::from_pairs(vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("X-Trace".to_string(), "abc".to_string()),
            ]);
            assert_eq!(fields.get("content-type"), Some("application/json"));
            assert_eq!(fields.get("CONTENT-TYPE"), Some("application/json"));
            assert_eq!(fields.get("x-trace"), Some("abc"));
            assert_eq!(fields.get("missing"), None);
            assert_eq!(fields.entries()[0].0, "Content-Type");
            assert_eq!(fields.len(), 2);
        }

        #[test]
        fn repeated_names_keep_the_first_value() {
            let fields = HeaderFields::from_pairs(vec![
                ("Cache-Control".to_string(), "no-store".to_string()),
                ("cache-control".to_string(), "max-age=0".to_string()),
            ]);
            assert_eq!(fields.len(), 1);
            assert_eq!(fields.get("cache-control"), Some("no-store"));
            assert_eq!(fields.entries()[0].0, "Cache-Control");
        }

        #[test]
        fn empty_header_names_are_dropped() {
            let fields = HeaderFields::from_pairs(vec![
                (String::new(), "orphan".to_string()),
                ("Server".to_string(), "wineglass".to_string()),
            ]);
            assert_eq!(fields.len(), 1);
            assert_eq!(fields.get("server"), Some("wineglass"));
            assert!(!fields.is_empty());
            assert!(HeaderFields::default().is_empty());
        }

        #[test]
        fn http_version_defaults_when_absent_or_blank() {
            assert_eq!(http_version(None), "HTTP/1.1");
            assert_eq!(http_version(Some("   ")), "HTTP/1.1");
            assert_eq!(http_version(Some("HTTP/2")), "HTTP/2");
            assert_eq!(http_version(Some(" HTTP/1.0 ")), "HTTP/1.0");
        }

        #[test]
        fn status_range_is_enforced_by_the_initializer_contract() {
            assert!(valid_status(100));
            assert!(valid_status(200));
            assert!(valid_status(599));
            assert!(!valid_status(99));
            assert!(!valid_status(600));
            assert!(!valid_status(-200));
        }
    }
}

use std::collections::HashMap;

use super::*;

/// Per-response data this module owns: the protocol version given to the
/// designated initializer. Header fields and the status code live in
/// `FrameworkState::responses`, which the HTTP bridge already maintains.
#[derive(Debug, Clone, Default)]
pub(super) struct ResponseHeaders {
    versions: HashMap<u64, String>,
}

fn nsstring(g: &mut FrameworkState, text: &str) -> u64 {
    let obj = g.objc.alloc_object("NSString");
    g.strings.insert(obj, text.to_string());
    obj
}

/// Read a guest `NSDictionary` of header fields into ordered name/value
/// pairs. Missing or non-string entries are skipped.
fn header_pairs(g: &FrameworkState, dict: u64) -> Vec<(String, String)> {
    let Some(pairs) = g.dictionaries.get(&dict) else {
        return Vec::new();
    };
    pairs
        .iter()
        .filter_map(|(key, value)| {
            let name = g.strings.get(key)?;
            let value = g.strings.get(value)?;
            Some((name.clone(), value.clone()))
        })
        .collect()
}

/// `+[NSHTTPURLResponse localizedStringForStatusCode:]`.
pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    name: &str,
    a: &wineglass_runtime::stubs::StubArgs,
    _mem: &GuestMemory,
) -> Option<StubOutcome> {
    if class != "NSHTTPURLResponse" {
        return None;
    }
    match name {
        "localizedStringForStatusCode:" => {
            let code = a.args[2] as i64;
            let text = engine::localized_status(code);
            Some(StubOutcome::Return(nsstring(g, &text)))
        }
        _ => None,
    }
}

/// `-[NSHTTPURLResponse ...]` for the members this module owns.
pub(super) fn instance_message(
    g: &mut FrameworkState,
    object: u64,
    name: &str,
    a: &wineglass_runtime::stubs::StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    if g.objc.object_class(object) != Some("NSHTTPURLResponse") {
        return None;
    }
    match name {
        "HTTPVersion" => {
            let stored = g.nshttp_headers.versions.get(&object).cloned();
            let version = engine::http_version(stored.as_deref());
            Some(StubOutcome::Return(nsstring(g, &version)))
        }
        // `-initWithURL:statusCode:HTTPVersion:headerFields:` is the
        // documented designated initializer of NSHTTPURLResponse.
        "initWithURL:statusCode:HTTPVersion:headerFields:" => {
            let url = a.args[2];
            let status = a.args[3] as i64;
            let version_ptr = a.args[4];
            let header_dict = a.args[5];
            if !engine::valid_status(status) {
                // Documented: the initializer returns nil when it cannot
                // build a response.
                return Some(StubOutcome::Return(0));
            }
            let version = if version_ptr == 0 {
                None
            } else {
                Some(g.resolve_string_arg(version_ptr, mem))
            };
            let fields = engine::HeaderFields::from_pairs(header_pairs(g, header_dict));
            let version = engine::http_version(version.as_deref());
            g.nshttp_headers.versions.insert(object, version);
            let mut headers = HashMap::new();
            for (name, value) in fields.entries() {
                headers.insert(name.clone(), value.clone());
            }
            g.responses.insert(object, (status as u16, headers));
            // The URL is kept where the URL accessor of the HTTP bridge
            // reads it once the bridge exposes that hook; until then the
            // object still answers status and headers correctly.
            if url != 0 {
                let text = g.resolve_string_arg(url, mem);
                if !text.is_empty() {
                    g.urls.insert(object, text);
                }
            }
            Some(StubOutcome::Return(object))
        }
        _ => None,
    }
}
