//! Bounded one-shot handoff from a user window close to the guest worker.
use std::{
    sync::{mpsc, OnceLock},
    time::{Duration, Instant},
};

pub(crate) const CLOSE_BUDGET: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct ShutdownSignal(OnceLock<Instant>);

impl ShutdownSignal {
    pub(crate) fn request(&self, now: Instant, budget: Duration) -> bool {
        self.0.set(now + budget).is_ok()
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.0.get().copied()
    }

    /// No ordinary shell exit or non-close event can wait for a worker.
    /// The budget includes any work already running when close was requested.
    pub(crate) fn wait<T>(
        &self,
        done: &mpsc::Receiver<T>,
    ) -> Option<Result<T, mpsc::RecvTimeoutError>> {
        let deadline = self.deadline()?;
        Some(done.recv_timeout(deadline.saturating_duration_since(Instant::now())))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClosePhase {
    ResignActive,
    EnterBackground,
}

impl ClosePhase {
    pub(crate) fn selector(self) -> &'static str {
        match self {
            Self::ResignActive => "applicationWillResignActive:",
            Self::EnterBackground => "applicationDidEnterBackground:",
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum DeliveryError<E> {
    Deadline,
    Callback(ClosePhase, E),
}

/// Leave iOS's optional termination callback unspecified: a guest can enter
/// background before shutdown without receiving applicationWillTerminate.
pub(crate) fn deliver<E>(
    deadline: Instant,
    mut execute: impl FnMut(ClosePhase) -> Result<bool, E>,
) -> Result<u8, DeliveryError<E>> {
    let mut dispatched = 0;
    for phase in [ClosePhase::ResignActive, ClosePhase::EnterBackground] {
        if Instant::now() >= deadline {
            return Err(DeliveryError::Deadline);
        }
        dispatched +=
            u8::from(execute(phase).map_err(|error| DeliveryError::Callback(phase, error))?);
    }
    if Instant::now() >= deadline {
        return Err(DeliveryError::Deadline);
    }
    Ok(dispatched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn idle_shell_exit_does_not_wait_and_close_can_only_be_requested_once() {
        let signal = ShutdownSignal::default();
        let (tx, rx) = mpsc::channel();
        assert_eq!(signal.wait(&rx), None);
        let now = Instant::now();
        assert!(signal.request(now, Duration::from_secs(2)));
        assert!(!signal.request(now, Duration::from_secs(4)));
        tx.send(7_u8).unwrap();
        assert_eq!(signal.wait(&rx), Some(Ok(7)));
    }

    #[test]
    fn expired_close_wait_and_disconnected_worker_are_not_success() {
        let signal = ShutdownSignal::default();
        let (tx, rx) = mpsc::channel::<u8>();
        assert!(signal.request(Instant::now(), Duration::ZERO));
        assert_eq!(signal.wait(&rx), Some(Err(mpsc::RecvTimeoutError::Timeout)));
        let signal = ShutdownSignal::default();
        assert!(signal.request(Instant::now(), Duration::from_secs(1)));
        drop(tx);
        assert_eq!(
            signal.wait(&rx),
            Some(Err(mpsc::RecvTimeoutError::Disconnected))
        );
    }

    #[test]
    fn callback_fault_stops_the_sequence_instead_of_attempting_background() {
        let mut visited = Vec::new();
        let result = deliver(Instant::now() + Duration::from_secs(1), |phase| {
            visited.push(phase);
            Err("guest fault")
        });
        assert_eq!(
            result,
            Err(DeliveryError::Callback(
                ClosePhase::ResignActive,
                "guest fault"
            ))
        );
        assert_eq!(visited, [ClosePhase::ResignActive]);
    }

    #[test]
    fn both_live_close_phases_are_ordered_and_expiration_never_starts_guest_code() {
        let mut visited = Vec::new();
        let result = deliver(Instant::now() + Duration::from_secs(1), |phase| {
            visited.push(phase);
            Ok::<_, ()>(true)
        });
        assert_eq!(result, Ok(2));
        assert_eq!(
            visited,
            [ClosePhase::ResignActive, ClosePhase::EnterBackground]
        );
        let result = deliver(Instant::now(), |_| -> Result<bool, ()> {
            panic!("expired shutdown must not start guest code")
        });
        assert_eq!(result, Err(DeliveryError::Deadline));
    }
}
