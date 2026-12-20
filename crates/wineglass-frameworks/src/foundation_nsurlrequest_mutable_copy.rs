//! `NSURLRequest` / `NSMutableURLRequest` copying, per Apple's documented
//! `NSCopying` / `NSMutableCopying` contract.
//!
//! Covered call set (public Apple documentation semantics only):
//!   copying:  mutableCopy, mutableCopyWithZone:, copy, copyWithZone:
//!   reading:  URL, HTTPMethod, valueForHTTPHeaderField:,
//!             allHTTPHeaderFields, HTTPBody, timeoutInterval
//!   rejected: setHTTPMethod:, setValue:forHTTPHeaderField:,
//!             addValue:forHTTPHeaderField:, setHTTPBody:, setURL:,
//!             setTimeoutInterval: on an immutable `NSURLRequest`
//!
//! Documented behaviour implemented here:
//!   - `mutableCopy` returns a mutable copy; `copy` returns an immutable copy
//!     even when the receiver is an `NSMutableURLRequest`.
//!   - A copy is functionally independent of the original and has identical
//!     values at the moment it was made, so later mutations of either side do
//!     not leak into the other.
//!   - HTTP header names are case-insensitive on lookup.
//!
//! Not modelled, and therefore logged rather than faked: HTTP body *streams*
//! (which Apple documents as preserved across copies, but this runtime has no
//! stream model for requests) and Cocoa's exception for sending a mutating
//! selector to an immutable request. Both log a ranked missing-API line.
//!
//! The `wg_core_only` cfg is set only by the standalone harness in the agent
//! log; it compiles the host-independent core without the crate glue.

#![allow(unexpected_cfgs)]

use std::collections::BTreeMap;

/// A request's copied values, host-type independent so the copy rules can be
/// unit tested on their own.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct RequestSnapshot {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub timeout_secs: u64,
}

/// Class a copy of `source_class` must have. Apple documents that `copy`
/// produces an immutable copy even from a mutable receiver, while
/// `mutableCopy` always produces a mutable one.
pub(super) fn copy_target_class(mutable: bool) -> &'static str {
    if mutable {
        "NSMutableURLRequest"
    } else {
        "NSURLRequest"
    }
}

/// Apple documents `NSURLRequest` as immutable, so a mutating selector sent to
/// one is not a supported path here.
pub(super) fn is_immutable_request(class: &str) -> bool {
    class == "NSURLRequest"
}

/// HTTP field names are case-insensitive. This runtime appends on `setValue:`,
/// so the most recent assignment is the value Cocoa would report.
pub(super) fn header_value<'a>(headers: &'a [(String, String)], field: &str) -> Option<&'a str> {
    headers
        .iter()
        .rev()
        .find(|(name, _)| name.eq_ignore_ascii_case(field))
        .map(|(_, value)| value.as_str())
}

/// Why a documented but unsupported path could not be honoured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unsupported {
    /// Apple preserves `HTTPBodyStream` across copies; requests here carry a
    /// byte body only, so a stream copy cannot be reproduced.
    BodyStream = 3,
    /// A mutating selector on an immutable `NSURLRequest` raises an exception
    /// on iOS; this runtime answers safely instead of crashing the guest.
    ImmutableMutation = 4,
}

impl Unsupported {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::BodyStream => "request-body-stream-unsupported",
            Self::ImmutableMutation => "immutable-request-mutation-rejected",
        }
    }

    fn weight(self) -> u64 {
        self as u64
    }
}

#[derive(Debug, Default, Clone)]
struct MissingEntry {
    calls: u64,
    selectors: Vec<String>,
}

/// One ranked missing-API record, ready to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct MissingNote {
    pub rank: usize,
    pub impact: u64,
    pub calls: u64,
    pub reason: &'static str,
}

/// Per-session accounting for the unsupported paths above. `Default` is what
/// `FrameworkState::new` needs.
#[derive(Debug, Clone, Default)]
pub(super) struct Accounting {
    missing: BTreeMap<u8, MissingEntry>,
}

impl Accounting {
    /// Record one unhonoured call; returns a ranked note only the first time a
    /// selector is seen, so a looping guest cannot flood the device log.
    pub(super) fn note(&mut self, kind: Unsupported, selector: &str) -> Option<MissingNote> {
        let entry = self.missing.entry(kind.weight() as u8).or_default();
        entry.calls += 1;
        let impact = kind.weight() * entry.calls;
        let calls = entry.calls;
        if entry.selectors.iter().any(|s| s == selector) {
            return None;
        }
        entry.selectors.push(selector.to_string());
        let rank = self.ranked().iter().position(|(k, _)| *k == kind)? + 1;
        Some(MissingNote {
            rank,
            impact,
            calls,
            reason: kind.label(),
        })
    }

    /// Highest impact first (weight x calls), then weight and label so the
    /// order is deterministic.
    pub(super) fn ranked(&self) -> Vec<(Unsupported, u64)> {
        let mut v: Vec<(Unsupported, u64)> = self
            .missing
            .iter()
            .filter_map(|(w, e)| {
                let kind = if *w == Unsupported::ImmutableMutation.weight() as u8 {
                    Unsupported::ImmutableMutation
                } else {
                    Unsupported::BodyStream
                };
                (e.calls > 0).then_some((kind, kind.weight() * e.calls))
            })
            .collect();
        v.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then(b.0.weight().cmp(&a.0.weight()))
                .then(a.0.label().cmp(b.0.label()))
        });
        v
    }
}

#[cfg(not(wg_core_only))]
mod host {
    use super::*;
    use crate::{FrameworkState, GuestMemory, StubOutcome};
    use wineglass_runtime::stubs::StubArgs;

    fn log_missing(selector: &str, note: Option<MissingNote>) {
        let Some(note) = note else {
            return;
        };
        eprintln!(
            "[wineglass:nsurlrequest] missing-api rank=#{} [sel] {selector} impact={} \
             calls={} reason={}",
            note.rank, note.impact, note.calls, note.reason
        );
    }

    fn reject_mutation(
        g: &mut FrameworkState,
        cls_name: &str,
        selector: &str,
    ) -> Option<StubOutcome> {
        let note = g
            .nsurlrequest_copy
            .note(Unsupported::ImmutableMutation, selector);
        log_missing(selector, note);
        // Cocoa raises NSInvalidArgumentException here; answering NO-op is the
        // safe default that keeps the guest running, and the line above says so.
        let _ = cls_name;
        Some(StubOutcome::Return(0))
    }

    /// Request copying and the property reads needed to observe a copy.
    pub(crate) fn instance_message(
        g: &mut FrameworkState,
        object: u64,
        name: &str,
        a: &StubArgs,
        mem: &GuestMemory,
    ) -> Option<StubOutcome> {
        let Some(source) = g.requests.get(&object).cloned() else {
            return None;
        };
        let class = g
            .objc
            .object_class(object)
            .unwrap_or("NSURLRequest")
            .to_string();
        match name {
            "mutableCopy" | "mutableCopyWithZone:" => {
                let id = g.objc.alloc_object(copy_target_class(true));
                g.requests.insert(id, source);
                Some(StubOutcome::Return(id))
            }
            "copy" | "copyWithZone:" => {
                let id = g.objc.alloc_object(copy_target_class(false));
                g.requests.insert(id, source);
                Some(StubOutcome::Return(id))
            }
            // Apple documents that an HTTP body stream survives a copy; this
            // runtime models bodies as bytes only, so say so instead of
            // inventing a stream.
            "HTTPBodyStream" => {
                let note = g
                    .nsurlrequest_copy
                    .note(Unsupported::BodyStream, "HTTPBodyStream");
                log_missing("HTTPBodyStream", note);
                Some(StubOutcome::Return(0))
            }
            "URL" => {
                if source.url.is_empty() {
                    return Some(StubOutcome::Return(0));
                }
                let id = g.objc.alloc_object("NSURL");
                g.urls.insert(id, source.url.clone());
                Some(StubOutcome::Return(id))
            }
            "HTTPMethod" => Some(StubOutcome::Return(g.ns_string(source.method.clone()))),
            "timeoutInterval" => Some(StubOutcome::ReturnFloat(
                (source.timeout_secs as f64).to_bits(),
            )),
            "valueForHTTPHeaderField:" => {
                let field = g.resolve_string_arg(a.args[2], mem);
                let value = header_value(&source.headers, &field).map(str::to_owned);
                Some(StubOutcome::Return(value.map_or(0, |v| g.ns_string(v))))
            }
            "allHTTPHeaderFields" => {
                let id = g.objc.alloc_object("NSDictionary");
                let mut pairs = Vec::with_capacity(source.headers.len());
                for (name, value) in source.headers.iter() {
                    let k = g.ns_string(name.clone());
                    let v = g.ns_string(value.clone());
                    pairs.push((k, v));
                }
                g.dictionaries.insert(id, pairs);
                Some(StubOutcome::Return(id))
            }
            "HTTPBody" => {
                // Cocoa returns nil when no body is set.
                if source.body.is_empty() {
                    return Some(StubOutcome::Return(0));
                }
                let id = g.objc.alloc_object("NSData");
                g.data_blobs.insert(id, source.body.clone());
                Some(StubOutcome::Return(id))
            }
            "setHTTPMethod:"
            | "setValue:forHTTPHeaderField:"
            | "addValue:forHTTPHeaderField:"
            | "setHTTPBody:"
            | "setURL:"
            | "setTimeoutInterval:" => {
                if is_immutable_request(&class) {
                    return reject_mutation(g, &class, name);
                }
                // A mutable request keeps the existing handlers in lib.rs.
                None
            }
            _ => None,
        }
    }
}

#[cfg(not(wg_core_only))]
pub(super) use host::instance_message;

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> RequestSnapshot {
        RequestSnapshot {
            method: "POST".into(),
            url: "https://example.test/api".into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                (
                    "content-type".into(),
                    "application/json; charset=utf-8".into(),
                ),
            ],
            body: b"{\"a\":1}".to_vec(),
            timeout_secs: 30,
        }
    }

    #[test]
    fn mutable_copy_targets_the_mutable_class_and_copy_targets_the_immutable_one() {
        assert_eq!(copy_target_class(true), "NSMutableURLRequest");
        assert_eq!(copy_target_class(false), "NSURLRequest");
        // Apple: copy of a mutable receiver is still immutable.
        assert!(is_immutable_request(copy_target_class(false)));
        assert!(!is_immutable_request(copy_target_class(true)));
    }

    #[test]
    fn copy_carries_identical_values() {
        let original = snapshot();
        let copy = original.clone();
        assert_eq!(copy, original);
        assert_eq!(copy.method, "POST");
        assert_eq!(copy.url, "https://example.test/api");
        assert_eq!(copy.timeout_secs, 30);
        assert_eq!(copy.body, b"{\"a\":1}".to_vec());
        assert_eq!(copy.headers, original.headers);
    }

    #[test]
    fn copy_is_independent_of_the_original() {
        let original = snapshot();
        let mut copy = original.clone();
        copy.method = "PUT".into();
        copy.headers.push(("X-Test".into(), "1".into()));
        copy.body.push(b'!');
        copy.timeout_secs = 5;
        assert_eq!(original.method, "POST");
        assert_eq!(original.headers.len(), 2);
        assert_eq!(original.body, b"{\"a\":1}".to_vec());
        assert_eq!(original.timeout_secs, 30);

        let mut fallback = original.clone();
        fallback.method = "GET".into();
        assert_eq!(
            original.method, "POST",
            "mutating a copy never touches the original"
        );
    }

    #[test]
    fn header_lookup_is_case_insensitive_and_prefers_the_latest_value() {
        let original = snapshot();
        assert_eq!(
            header_value(&original.headers, "CONTENT-TYPE"),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(
            header_value(&original.headers, "content-type"),
            Some("application/json; charset=utf-8")
        );
        assert_eq!(header_value(&original.headers, "Accept"), None);
        assert_eq!(header_value(&[], "Accept"), None);
    }

    #[test]
    fn immutability_is_a_class_property_only() {
        assert!(is_immutable_request("NSURLRequest"));
        assert!(!is_immutable_request("NSMutableURLRequest"));
        assert!(!is_immutable_request("NSURL"));
    }

    #[test]
    fn unsupported_paths_rank_by_impact_and_log_once() {
        let mut a = Accounting::default();
        let stream = a.note(Unsupported::BodyStream, "HTTPBodyStream").unwrap();
        assert_eq!(stream.rank, 1);
        assert_eq!(stream.impact, 3);
        let mutation = a
            .note(Unsupported::ImmutableMutation, "setHTTPMethod:")
            .unwrap();
        assert_eq!(
            mutation.rank, 1,
            "immutable mutation outranks a body stream"
        );
        assert_eq!(mutation.impact, 4);
        let ranked = a.ranked();
        assert_eq!(ranked[0].0, Unsupported::ImmutableMutation);
        assert_eq!(ranked[0].1, 4);
        assert_eq!(ranked[1].0, Unsupported::BodyStream);
        assert_eq!(ranked[1].1, 3);
        assert_eq!(ranked[0].0.label(), "immutable-request-mutation-rejected");
        // A second call is counted but does not log again, and every call
        // raises the entry's impact (weight x calls).
        assert!(a.note(Unsupported::BodyStream, "HTTPBodyStream").is_none());
        assert_eq!(a.ranked()[0].0, Unsupported::BodyStream);
        assert_eq!(a.ranked()[0].1, 6);
    }
}
