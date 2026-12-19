//! Bounded diagnostic history for guest import calls. The total is independent
//! of the retained tail; neither logging nor snapshotting changes dispatch.
use super::StubCall;
use std::collections::VecDeque;
use std::ops::Index;

pub const DEFAULT_STUB_LOG_LIMIT: usize = 4_096;

/// A rolling tail of guest import attempts in invocation order.
#[derive(Clone, Debug)]
pub struct StubLog {
    limit: usize,
    total: u64,
    recent: VecDeque<StubCall>,
}

/// Owned records after a prior count, with explicit loss if the ring wrapped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogSnapshot {
    /// Total import attempts at the time of this snapshot. Use as the next cursor.
    pub total: u64,
    /// Number of attempts after the requested cursor no longer retained.
    pub dropped: u64,
    /// Retained records after the cursor, oldest first.
    pub calls: Vec<StubCall>,
}

impl Default for StubLog {
    fn default() -> Self {
        Self::with_limit(DEFAULT_STUB_LOG_LIMIT)
    }
}

impl StubLog {
    /// A zero limit records totals only. Empty logs allocate no record storage.
    pub fn with_limit(limit: usize) -> Self {
        Self {
            limit,
            total: 0,
            recent: VecDeque::new(),
        }
    }

    /// Keep a diagnostic record even when the subsequent dispatch cannot resolve the import.
    /// On wrap, reuse the evicted record's allocation instead of allocating a name per call.
    pub fn record(&mut self, name: &str, args: [u64; 8], call_site: u64) {
        self.total = self.total.saturating_add(1);
        if self.limit == 0 {
            return;
        }

        let call = if self.recent.len() == self.limit {
            let mut call = self.recent.pop_front().expect("nonempty full ring");
            call.name.clear();
            call.name.push_str(name);
            call.args = args;
            call.call_site = call_site;
            call
        } else {
            StubCall {
                name: name.to_owned(),
                args,
                call_site,
            }
        };
        self.recent.push_back(call);
    }

    /// Count of calls retained in memory, not the cumulative count.
    pub fn len(&self) -> usize {
        self.recent.len()
    }

    pub fn is_empty(&self) -> bool {
        self.recent.is_empty()
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    /// Count of all older attempts no longer retained, including zero-retention logs.
    pub fn dropped(&self) -> u64 {
        self.total.saturating_sub(self.len() as u64)
    }

    pub fn last(&self) -> Option<&StubCall> {
        self.recent.back()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &StubCall> + ExactSizeIterator + '_ {
        self.recent.iter()
    }

    /// Clone only the retained tail, oldest first.
    pub fn snapshot(&self) -> Vec<StubCall> {
        self.iter().cloned().collect()
    }

    /// Query after a previous total. Report a gap if the requested records have
    /// already rolled out, or an empty result if the cursor is current or ahead.
    pub fn snapshot_since(&self, after_total: u64) -> LogSnapshot {
        let retired = self.dropped();
        let skip = after_total.saturating_sub(retired).min(self.len() as u64) as usize;
        LogSnapshot {
            total: self.total,
            dropped: retired.saturating_sub(after_total),
            calls: self.iter().skip(skip).cloned().collect(),
        }
    }
}

impl Index<usize> for StubLog {
    type Output = StubCall;

    fn index(&self, index: usize) -> &Self::Output {
        &self.recent[index]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retains_the_newest_calls_and_counts_every_attempt() {
        let mut log = StubLog::with_limit(3);
        for i in 1..=7 {
            log.record("_objc_msgSend", [i; 8], i);
        }
        assert_eq!(log.len(), 3);
        assert_eq!(log.total(), 7);
        assert_eq!(log.dropped(), 4);
        assert_eq!(log[0].call_site, 5);
        assert_eq!(log.last().unwrap().args, [7; 8]);
        assert_eq!(
            log.snapshot()
                .iter()
                .map(|c| c.call_site)
                .collect::<Vec<_>>(),
            [5, 6, 7]
        );
    }

    #[test]
    fn snapshots_report_cursor_gaps_and_keep_chronological_order() {
        let mut log = StubLog::with_limit(3);
        for i in 1..=5 {
            log.record("_write", [0; 8], i);
        }
        let first = log.snapshot_since(1);
        assert_eq!((first.total, first.dropped), (5, 1));
        assert_eq!(
            first.calls.iter().map(|c| c.call_site).collect::<Vec<_>>(),
            [3, 4, 5]
        );
        log.record("_read", [0; 8], 6);
        log.record("_write", [0; 8], 7);
        let second = log.snapshot_since(first.total);
        assert_eq!((second.total, second.dropped), (7, 0));
        assert_eq!(
            second.calls.iter().map(|c| c.call_site).collect::<Vec<_>>(),
            [6, 7]
        );
        assert!(log.snapshot_since(second.total).calls.is_empty());
        assert_eq!(log.snapshot_since(u64::MAX).dropped, 0);
    }

    #[test]
    fn retains_no_entries_at_zero_limit_but_still_counts() {
        let mut log = StubLog::with_limit(0);
        log.record("_write", [0; 8], 0);
        log.record("_unknown", [0; 8], 1);
        assert!(log.is_empty());
        assert!(log.last().is_none());
        let delta = log.snapshot_since(0);
        assert_eq!((delta.total, delta.dropped), (2, 2));
        assert!(delta.calls.is_empty());
    }

    #[test]
    fn a_full_ring_reuses_name_storage_and_preserves_owned_snapshots() {
        let mut log = StubLog::with_limit(2);
        log.record("_pthread_mutex_unlock", [0; 8], 1);
        log.record("_write", [0; 8], 2);
        let saved = log.snapshot();
        let recycled_name = log[0].name.as_ptr();
        log.record("_read", [0; 8], 3);
        assert_eq!(log.last().unwrap().name.as_ptr(), recycled_name);
        assert_eq!(saved[0].name, "_pthread_mutex_unlock");
        assert_eq!(log.last().unwrap().name, "_read");
    }

    #[test]
    fn large_call_stream_never_grows_retention_or_snapshot() {
        let mut log = StubLog::default();
        for i in 0..200_000 {
            log.record("_objc_msgSend", [i; 8], i);
        }
        assert_eq!(log.total(), 200_000);
        assert_eq!(log.len(), DEFAULT_STUB_LOG_LIMIT);
        assert_eq!(log.snapshot().len(), DEFAULT_STUB_LOG_LIMIT);
        assert_eq!(log[0].call_site, 200_000 - DEFAULT_STUB_LOG_LIMIT as u64);
        assert_eq!(log.last().unwrap().call_site, 199_999);
    }
}
