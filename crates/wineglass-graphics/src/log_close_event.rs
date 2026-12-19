//! Windows log-viewer close signal. The launcher owns the ACL and creates
//! the event; this watcher can only observe an existing event in its session.

fn valid_name(name: &str) -> bool {
    name.strip_prefix(r"Local\WineglassLogClose-")
        .is_some_and(|suffix| {
            suffix.len() == 32
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

#[cfg(windows)]
pub(super) fn subscribe_from_env(
    on_close: impl FnOnce() + Send + 'static,
) -> Option<platform::Waiter> {
    let candidate = std::env::var_os("WINEGLASS_LOG_CLOSE_EVENT")?;
    platform::subscribe(candidate.to_str()?, on_close)
}

#[cfg(windows)]
mod platform {
    use super::valid_name;
    use std::{
        ffi::c_void,
        ptr::NonNull,
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
    };

    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    const CANCEL_CHECK_MS: u32 = 100;

    #[link(name = "kernel32")]
    extern "system" {
        fn OpenEventW(desired_access: u32, inherit: i32, name: *const u16) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    pub(super) fn wide_name(name: &str) -> Option<Vec<u16>> {
        valid_name(name).then(|| name.encode_utf16().chain([0]).collect())
    }

    pub(super) struct OwnedEvent(NonNull<c_void>);

    // An owned Win32 kernel HANDLE may move to another process-local thread.
    // Only the owner calls CloseHandle; there is no shared mutable state here.
    unsafe impl Send for OwnedEvent {}

    impl OwnedEvent {
        /// The non-null input is one newly acquired, exclusively owned event handle.
        pub(super) unsafe fn from_raw(handle: *mut c_void) -> Option<Self> {
            NonNull::new(handle).map(Self)
        }

        pub(super) fn open(name: &str) -> Option<Self> {
            let wide = wide_name(name)?;
            // Read/synchronize only, non-inheritable. No event creation,
            // modification, or object ownership metadata access.
            unsafe { Self::from_raw(OpenEventW(SYNCHRONIZE, 0, wide.as_ptr())) }
        }

        pub(super) fn as_raw(&self) -> *mut c_void {
            self.0.as_ptr()
        }
    }

    impl Drop for OwnedEvent {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.as_raw()) };
        }
    }

    pub(crate) struct Waiter(Arc<AtomicBool>);

    impl Drop for Waiter {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    pub(super) fn subscribe(
        name: &str,
        on_close: impl FnOnce() + Send + 'static,
    ) -> Option<Waiter> {
        let handle = OwnedEvent::open(name)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&cancelled);
        // Keep the UI and guest threads free. The OS wakes immediately for the
        // signal; the short timeout is only to check local shell teardown.
        std::thread::Builder::new()
            .name("wineglass-log-close".into())
            .spawn(move || {
                while !stopping.load(Ordering::Acquire) {
                    match unsafe { WaitForSingleObject(handle.as_raw(), CANCEL_CHECK_MS) } {
                        WAIT_OBJECT_0 => {
                            if !stopping.load(Ordering::Acquire) {
                                on_close();
                            }
                            return;
                        }
                        WAIT_TIMEOUT => {}
                        _ => return, // Closed/invalid OS handle is not a request.
                    }
                }
            })
            .ok()?;
        // Never join the host wait thread from the event loop.
        Some(Waiter(cancelled))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_session_local_lowercase_event_names_are_accepted() {
        let nonce = "0123456789abcdef0123456789abcdef";
        assert!(valid_name(&format!(r"Local\WineglassLogClose-{nonce}")));
        for bad in [
            format!(r"Global\WineglassLogClose-{nonce}"),
            format!(r"Local\WineglassLogClose-{}", nonce.to_uppercase()),
            format!(r"local\WineglassLogClose-{nonce}"),
            format!(r"Local\Other-{nonce}"),
            format!(r"Local\WineglassLogClose-{nonce}\"),
            format!(r"Local\WineglassLogClose-{nonce} "),
            format!(r"Local\WineglassLogClose-{}x", &nonce[..31]),
            format!(r"Local\WineglassLogClose-{}", &nonce[..31]),
            format!(r"Local\WineglassLogClose-{nonce}0"),
            format!(r"Local\WineglassLogClose-{}{}", &nonce[..31], '\0'),
            format!(r"Local\WineglassLogClose-{}é", &nonce[..31]),
        ] {
            assert!(!valid_name(&bad));
        }
    }

    #[cfg(windows)]
    mod windows_fixture {
        use super::super::platform::{self, OwnedEvent, Waiter};
        use std::{
            ffi::c_void,
            ptr,
            sync::mpsc,
            time::{Duration, SystemTime, UNIX_EPOCH},
        };

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateEventW(
                attr: *const c_void,
                manual_reset: i32,
                initial: i32,
                name: *const u16,
            ) -> *mut c_void;
            fn GetLastError() -> u32;
            fn SetEvent(event: *mut c_void) -> i32;
        }

        fn name() -> String {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let fresh = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let unique = fresh
                ^ (u128::from(std::process::id()) << 64)
                ^ u128::from(NEXT.fetch_add(1, Ordering::Relaxed));
            format!(r"Local\WineglassLogClose-{unique:032x}")
        }

        fn fixture() -> (String, OwnedEvent) {
            let name = name();
            let wide = platform::wide_name(&name).unwrap();
            let raw = unsafe { CreateEventW(ptr::null(), 1, 0, wide.as_ptr()) };
            let last_error = unsafe { GetLastError() };
            // Only signal a freshly created synthetic object, never an existing
            // object from another test, process, or real running game.
            let owned = unsafe { OwnedEvent::from_raw(raw) }.unwrap();
            assert_ne!(last_error, 183); // ERROR_ALREADY_EXISTS
            (name, owned)
        }

        fn listener(name: &str) -> (Waiter, mpsc::Receiver<()>) {
            let (tx, rx) = mpsc::channel();
            let watcher = platform::subscribe(name, move || {
                let _ = tx.send(());
            })
            .unwrap();
            (watcher, rx)
        }

        #[test]
        fn existing_event_wakes_once_and_subscriber_is_not_allowed_to_signal() {
            let (name, owner) = fixture();
            let subscriber = OwnedEvent::open(&name).unwrap();
            assert_eq!(unsafe { SetEvent(subscriber.as_raw()) }, 0);
            let (_watcher, published) = listener(&name);
            assert_eq!(
                published.recv_timeout(Duration::from_millis(20)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            assert_ne!(unsafe { SetEvent(owner.as_raw()) }, 0);
            assert_eq!(published.recv_timeout(Duration::from_secs(2)), Ok(()));
            assert_eq!(
                published.recv_timeout(Duration::from_secs(2)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            );
        }

        #[test]
        fn stopped_shell_listener_ignores_a_signal_and_missing_event_is_not_created() {
            let missing = name();
            assert!(OwnedEvent::open(&missing).is_none());
            assert!(
                platform::subscribe(&missing, || panic!("missing event was created")).is_none()
            );
            let (name, owner) = fixture();
            let (watcher, published) = listener(&name);
            drop(watcher);
            assert_ne!(unsafe { SetEvent(owner.as_raw()) }, 0);
            assert_eq!(
                published.recv_timeout(Duration::from_secs(2)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            );
        }
    }
}
