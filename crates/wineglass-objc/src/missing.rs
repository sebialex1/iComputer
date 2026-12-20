//! Universal missing-API accounting.
//!
//! Unresolved C imports and unknown ObjC selectors are answered with a safe
//! default (0 / nil / NO) instead of aborting; each hit is recorded here,
//! deduplicated by kind + symbol, and ranked by impact. Nothing in this
//! module knows about any particular app.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Value every missing API returns: 0 / nil / NO / 0.0.
pub const SAFE_DEFAULT: u64 = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MissingKind {
    /// Unresolved C import (function).
    Import,
    /// Unknown ObjC instance selector.
    Selector,
    /// Unknown ObjC class selector.
    ClassSelector,
}

impl MissingKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Selector => "-sel",
            Self::ClassSelector => "+sel",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingEntry {
    pub kind: MissingKind,
    /// Symbol, or `Class sel` / `sel` for selectors.
    pub name: String,
    pub calls: u64,
    pub main_thread_calls: u64,
    /// Calls where the caller's use of the return value is known to be used.
    pub return_used_calls: u64,
    /// Calls where use of the return value cannot be known (the interpreter
    /// cannot see the caller's liveness), so a fabricated default may be consumed.
    pub return_unknown_calls: u64,
    pub first_call_site: u64,
}

impl MissingEntry {
    /// Impact score: every call counts once; main-thread calls count extra
    /// (they can stall startup or the UI); calls whose result may be consumed
    /// count extra because a wrong default propagates.
    pub fn impact(&self) -> u64 {
        self.calls
            + self.main_thread_calls * 4
            + self.return_used_calls * 2
            + self.return_unknown_calls
    }
}

#[derive(Debug, Default, Clone)]
pub struct MissingApiLog {
    entries: HashMap<(MissingKind, String), MissingEntry>,
}

impl MissingApiLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one hit. `return_used`: Some(true/false) when known, None when unknowable.
    /// Returns true the first time this symbol is seen (caller may log once).
    pub fn record(
        &mut self,
        kind: MissingKind,
        name: &str,
        on_main_thread: bool,
        return_used: Option<bool>,
        call_site: u64,
    ) -> bool {
        let key = (kind, name.to_string());
        let first = !self.entries.contains_key(&key);
        let e = self.entries.entry(key).or_insert_with(|| MissingEntry {
            kind,
            name: name.to_string(),
            calls: 0,
            main_thread_calls: 0,
            return_used_calls: 0,
            return_unknown_calls: 0,
            first_call_site: call_site,
        });
        e.calls += 1;
        if on_main_thread {
            e.main_thread_calls += 1;
        }
        match return_used {
            Some(true) => e.return_used_calls += 1,
            Some(false) => {}
            None => e.return_unknown_calls += 1,
        }
        first
    }

    pub fn record_selector(
        &mut self,
        class: Option<&str>,
        selector: &str,
        is_class_method: bool,
        on_main_thread: bool,
        call_site: u64,
    ) -> bool {
        let name = match class {
            Some(c) => format!("{c} {selector}"),
            None => selector.to_string(),
        };
        let kind = if is_class_method {
            MissingKind::ClassSelector
        } else {
            MissingKind::Selector
        };
        self.record(kind, &name, on_main_thread, None, call_site)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
    pub fn total_calls(&self) -> u64 {
        self.entries.values().map(|e| e.calls).sum()
    }

    /// Highest impact first; ties broken by calls then name for determinism.
    pub fn ranked(&self) -> Vec<MissingEntry> {
        let mut v: Vec<_> = self.entries.values().cloned().collect();
        v.sort_by(|a, b| {
            b.impact()
                .cmp(&a.impact())
                .then(b.calls.cmp(&a.calls))
                .then(a.name.cmp(&b.name))
                .then(a.kind.cmp(&b.kind))
        });
        v
    }

    /// Log-ready ranked summary of the top `n` entries.
    pub fn summary(&self, n: usize) -> String {
        let ranked = self.ranked();
        let mut out = format!(
            "missing API summary: {} distinct, {} calls (showing top {})",
            ranked.len(),
            self.total_calls(),
            n.min(ranked.len())
        );
        for (i, e) in ranked.iter().take(n).enumerate() {
            out.push_str(&format!(
                "\n  #{} [{}] {} impact={} calls={} main={} ret_used={} ret_unknown={} first_site=0x{:x}",
                i + 1,
                e.kind.label(),
                e.name,
                e.impact(),
                e.calls,
                e.main_thread_calls,
                e.return_used_calls,
                e.return_unknown_calls,
                e.first_call_site
            ));
        }
        out
    }
}

/// Cloneable handle shared between stub handlers and the session logger.
#[derive(Debug, Default, Clone)]
pub struct SharedMissingApi(Arc<Mutex<MissingApiLog>>);

impl SharedMissingApi {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with<R>(&self, f: impl FnOnce(&mut MissingApiLog) -> R) -> R {
        f(&mut self.0.lock().unwrap_or_else(|p| p.into_inner()))
    }
    pub fn summary(&self, n: usize) -> String {
        self.with(|l| l.summary(n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupes_and_ranks_by_impact() {
        let mut l = MissingApiLog::new();
        assert!(l.record(MissingKind::Import, "_foo", false, None, 0x10));
        assert!(!l.record(MissingKind::Import, "_foo", false, None, 0x20));
        for _ in 0..3 {
            l.record(MissingKind::Import, "_bar", true, Some(true), 0x30);
        }
        l.record_selector(Some("UIView"), "wobble", false, true, 0x40);
        assert_eq!(l.len(), 3);
        assert_eq!(l.total_calls(), 6);
        let r = l.ranked();
        assert_eq!(r[0].name, "_bar"); // 3 + 12 + 6
        assert_eq!(r[0].first_call_site, 0x30);
        assert_eq!(r[1].name, "UIView wobble"); // 1 + 4 + 1
        assert_eq!(r[2].name, "_foo"); // 2 + 2
        assert_eq!(r[2].first_call_site, 0x10);
    }

    #[test]
    fn summary_top_n_and_kinds_distinct() {
        let mut l = MissingApiLog::new();
        l.record(MissingKind::Selector, "x", false, None, 1);
        l.record(MissingKind::ClassSelector, "x", false, None, 1);
        assert_eq!(l.len(), 2);
        let s = l.summary(1);
        assert!(s.contains("2 distinct"));
        assert!(s.contains("#1"));
        assert!(!s.contains("#2"));
        assert_eq!(SAFE_DEFAULT, 0);
    }

    #[test]
    fn shared_handle() {
        let s = SharedMissingApi::new();
        let s2 = s.clone();
        s2.with(|l| l.record(MissingKind::Import, "_a", true, None, 0));
        assert!(s.summary(5).contains("_a"));
    }
}
