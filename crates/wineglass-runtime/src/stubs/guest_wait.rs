//! Bounded nonblocking completion for a parked guest worker thread.
use super::GuestMemory;
use std::{fmt, sync::Arc, time::Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuestWaitResult {
    Pending,
    Return(u64),
    Errno(u32),
}

type Poll = dyn Fn(&mut GuestMemory, bool) -> GuestWaitResult + Send + Sync;
type Observer = dyn Fn(GuestWaitResult) + Send + Sync;

#[derive(Clone)]
pub struct GuestWait {
    pub(crate) deadline: Instant,
    // Any arguments retained across a yield must be on the parked worker's
    // own live stack. The probe must also revalidate its original snapshots.
    pub(crate) stack_ranges: Vec<(u64, usize)>,
    pub(crate) poll: Arc<Poll>,
    observer: Option<Arc<Observer>>,
}

impl GuestWait {
    pub(crate) fn new(
        deadline: Instant,
        stack_ranges: Vec<(u64, usize)>,
        poll: impl Fn(&mut GuestMemory, bool) -> GuestWaitResult + Send + Sync + 'static,
    ) -> Self {
        Self {
            deadline,
            stack_ranges,
            poll: Arc::new(poll),
            observer: None,
        }
    }
}

impl GuestWait {
    pub(crate) fn observe_completion(
        &mut self,
        observer: impl Fn(GuestWaitResult) + Send + Sync + 'static,
    ) {
        self.observer = Some(Arc::new(observer));
    }

    pub(crate) fn notify_completion(&self, result: GuestWaitResult) {
        if let Some(observer) = &self.observer {
            observer(result);
        }
    }
}

impl fmt::Debug for GuestWait {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("GuestWait").finish_non_exhaustive()
    }
}
impl PartialEq for GuestWait {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline
            && self.stack_ranges == other.stack_ranges
            && Arc::ptr_eq(&self.poll, &other.poll)
    }
}
impl Eq for GuestWait {}
