//! NSURLSessionDataTask lifecycle over a real host transport.
//!
//! A data task is created suspended. `resume` starts the caller-supplied
//! transport on a dedicated worker thread; `cancel` ends the task exactly once.
//! The transport is a closure so the guest path can plug in its own request
//! plan (redirects, content-encoding) without this module knowing about
//! Foundation types, and so the transport stays universal - no app, bundle or
//! URL-specific behaviour lives here.
//!
//! Delivery contract, matching NSURLSession's "completion fires once":
//! - `Completion::Finished(value)` only if the transport completed before a
//!   cancel took effect.
//! - `Completion::Cancelled` exactly once for any cancel, whether the task was
//!   still suspended (transport never runs) or mid-flight (the transport's
//!   result is discarded, never handed to the guest).
//! - A cancelled task never delivers `Finished`; a finished task ignores a
//!   later cancel and returns `false` from `cancel`.
//!
//! The transport receives a [`CancelToken`] so a long request can stop early.
//! A transport that ignores the token is still safe: its result is dropped.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// Lifecycle states of a data task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    /// Created, `resume` not called yet (or the worker never started).
    Suspended,
    /// `resume` started the transport thread.
    Running,
    /// Transport returned a value and it was delivered.
    Completed,
    /// Cancelled; at most a `Completion::Cancelled` was delivered.
    Cancelled,
}

impl TaskState {
    fn from_u8(raw: u8) -> Self {
        match raw {
            1 => Self::Running,
            2 => Self::Completed,
            3 => Self::Cancelled,
            _ => Self::Suspended,
        }
    }
}

impl std::fmt::Display for TaskState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Suspended => "suspended",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        };
        f.write_str(name)
    }
}

/// `NSURLErrorCancelled`: the code a cancelled task must report to its
/// delegate. Kept here so the guest path never invents its own value.
pub const NSURL_ERROR_CANCELLED: i64 = -999;

const SUSPENDED: u8 = 0;
const RUNNING: u8 = 1;
const COMPLETED: u8 = 2;
const CANCELLED: u8 = 3;

/// What a task hands back to its owner. Delivered at most once.
#[derive(Debug)]
pub enum Completion<T> {
    /// The transport finished before a cancel took effect.
    Finished(T),
    /// The task was cancelled; `T` is never delivered.
    Cancelled,
}

/// Cooperative cancellation view handed to the transport closure.
#[derive(Debug, Clone)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    /// True once `cancel` has been called on the owning task.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }
}

// Always-on diagnostics: one short line per lifecycle transition, capped so a
// looping guest cannot flood logcat. No URL, header, body or guest address is
// ever printed - only source-defined phase names and sizes.
const TASK_LOG_LIMIT: usize = 256;
static TASK_LOGS: AtomicUsize = AtomicUsize::new(0);

fn task_log(phase: &'static str) {
    if TASK_LOGS.fetch_add(1, Ordering::Relaxed) >= TASK_LOG_LIMIT {
        return;
    }
    eprintln!("[wineglass:urlsession] phase={phase} transport=host");
}

struct Inner<T> {
    cancel: Arc<AtomicBool>,
    deliver: Mutex<Option<Box<dyn FnOnce(Completion<T>) + Send>>>,
    delivered: AtomicBool,
}

impl<T> Inner<T> {
    /// Runs the delivery callback unless one already ran. Exactly once.
    fn settle(&self, completion: Completion<T>) {
        if self.delivered.swap(true, Ordering::AcqRel) {
            return;
        }
        let callback = self.deliver.lock().unwrap().take();
        if let Some(callback) = callback {
            callback(completion);
        }
    }
}

/// A resumable, cancellable unit of host networking.
///
/// `T` is whatever the transport produces (for the guest path, the response or
/// error plus the final URL); this module only sequences it.
pub struct DataTask<T> {
    inner: Arc<Inner<T>>,
    state: Arc<AtomicU8>,
    transport: Mutex<Option<Box<dyn FnOnce(&CancelToken) -> T + Send>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl<T: Send + 'static> DataTask<T> {
    /// Builds a suspended task. Nothing runs until [`DataTask::resume`].
    pub fn new<F, D>(transport: F, deliver: D) -> Self
    where
        F: FnOnce(&CancelToken) -> T + Send + 'static,
        D: FnOnce(Completion<T>) + Send + 'static,
    {
        Self {
            inner: Arc::new(Inner {
                cancel: Arc::new(AtomicBool::new(false)),
                deliver: Mutex::new(Some(Box::new(deliver))),
                delivered: AtomicBool::new(false),
            }),
            state: Arc::new(AtomicU8::new(SUSPENDED)),
            transport: Mutex::new(Some(Box::new(transport))),
            worker: Mutex::new(None),
        }
    }

    /// Current lifecycle state.
    pub fn state(&self) -> TaskState {
        TaskState::from_u8(self.state.load(Ordering::Acquire))
    }

    /// Starts the transport on a worker thread. Returns `true` only for the
    /// call that actually started it; a second `resume`, or a `resume` after
    /// `cancel`, returns `false` and does nothing.
    pub fn resume(&self) -> bool {
        let started = self
            .state
            .compare_exchange(SUSPENDED, RUNNING, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if !started {
            task_log("task.resume-ignored");
            return false;
        }
        let transport = self.transport.lock().unwrap().take();
        let Some(transport) = transport else {
            // No transport left (should not happen): fail closed, never hang.
            self.state.store(SUSPENDED, Ordering::Release);
            task_log("task.resume-missing-transport");
            return false;
        };
        let worker_inner = self.inner.clone();
        let worker_state = self.state.clone();
        let spawned = std::thread::Builder::new()
            .name("urlsession-data-task".into())
            .spawn(move || {
                let token = CancelToken {
                    flag: worker_inner.cancel.clone(),
                };
                let value = transport(&token);
                // Only a still-running task may complete with a value; a
                // concurrent cancel wins and its Cancelled delivery stands.
                let finished = worker_state
                    .compare_exchange(RUNNING, COMPLETED, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok();
                if finished {
                    task_log("task.finish");
                    worker_inner.settle(Completion::Finished(value));
                } else {
                    // Already cancelled: the value is dropped, not delivered.
                    drop(value);
                }
            });
        match spawned {
            Ok(handle) => {
                *self.worker.lock().unwrap() = Some(handle);
                task_log("task.resume");
                true
            }
            Err(error) => {
                eprintln!(
                    "[wineglass:urlsession] phase=task.spawn-failed kind={:?}",
                    error.kind()
                );
                self.state.store(SUSPENDED, Ordering::Release);
                false
            }
        }
    }

    /// Cancels the task. Returns `true` if this call cancelled it, `false` if it
    /// had already completed or was already cancelled. Never blocks on the
    /// transport thread.
    pub fn cancel(&self) -> bool {
        loop {
            match self.state.load(Ordering::Acquire) {
                COMPLETED | CANCELLED => return false,
                current => {
                    if self
                        .state
                        .compare_exchange(current, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        break;
                    }
                }
            }
        }
        self.inner.cancel.store(true, Ordering::Release);
        task_log("task.cancel");
        self.inner.settle(Completion::Cancelled);
        true
    }

    /// Blocks until the transport thread exits (if one exists). Intended for
    /// tests and orderly shutdown, never for the guest path.
    pub fn wait(&self) {
        let handle = self.worker.lock().unwrap().take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{execute_http, HttpRequest, NetworkPolicy};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    fn body_of(result: &Result<crate::net::HttpResponse, crate::net::NetworkError>) -> String {
        match result {
            Ok(response) => String::from_utf8_lossy(&response.body).into_owned(),
            Err(error) => format!("error: {error}"),
        }
    }

    /// End to end over a real TCP socket: resume drives the real host transport
    /// (plain HTTP against a loopback server that answers one request).
    #[test]
    fn resume_runs_real_transport_against_real_host() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request);
            let body = "urlsession-task-body";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).unwrap();
        });

        let url = format!("http://{addr}/task");
        let (tx, rx) = mpsc::channel();
        let task = DataTask::new(
            move |_token| {
                execute_http(
                    &HttpRequest::get(url),
                    NetworkPolicy {
                        allow_local_network: true,
                    },
                )
            },
            move |completion| {
                tx.send(match completion {
                    Completion::Finished(result) => format!("finished:{}", body_of(&result)),
                    Completion::Cancelled => "cancelled".to_string(),
                })
                .unwrap();
            },
        );
        assert_eq!(task.state(), TaskState::Suspended);
        assert!(task.resume(), "first resume must start the transport");
        let delivered = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("transport must deliver within 10s");
        assert_eq!(delivered, "finished:urlsession-task-body");
        task.wait();
        assert_eq!(task.state(), TaskState::Completed);
        server.join().unwrap();
    }

    /// A suspended task that is cancelled never touches the network and reports
    /// exactly one cancellation.
    #[test]
    fn cancel_before_resume_never_runs_transport() {
        let ran = Arc::new(AtomicBool::new(false));
        let ran_in_transport = ran.clone();
        let deliveries = Arc::new(AtomicUsize::new(0));
        let counted = deliveries.clone();
        let task = DataTask::new(
            move |_token| {
                ran_in_transport.store(true, Ordering::Release);
                "unexpected".to_string()
            },
            move |completion| {
                counted.fetch_add(1, Ordering::AcqRel);
                assert!(matches!(completion, Completion::Cancelled));
            },
        );
        assert!(task.cancel(), "suspended task must be cancellable");
        assert_eq!(task.state(), TaskState::Cancelled);
        assert!(!task.resume(), "resume after cancel must not start");
        task.wait();
        assert!(!ran.load(Ordering::Acquire), "transport must not run");
        assert!(!task.cancel(), "second cancel must report no transition");
        assert_eq!(deliveries.load(Ordering::Acquire), 1);
    }

    /// A cancel that lands while the transport is blocked discards the result:
    /// the guest sees one Cancelled, never the value.
    #[test]
    fn cancel_during_flight_discards_transport_result() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<String>();
        let release = Mutex::new(release_rx);
        let task = DataTask::new(
            move |token| {
                started_tx.send(()).unwrap();
                // Wait until the test has cancelled, or until a cancel token
                // fires; the value is produced either way.
                release.lock().unwrap().recv().unwrap();
                assert!(token.is_cancelled(), "token must observe the cancel");
                "late-value".to_string()
            },
            move |completion| {
                done_tx
                    .send(match completion {
                        Completion::Finished(value) => format!("finished:{value}"),
                        Completion::Cancelled => "cancelled".to_string(),
                    })
                    .unwrap();
            },
        );
        assert!(task.resume());
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("transport must start");
        assert!(task.cancel(), "running task must be cancellable");
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "cancelled"
        );
        release_tx.send(()).unwrap();
        task.wait();
        assert_eq!(task.state(), TaskState::Cancelled);
        assert!(
            done_rx.recv_timeout(Duration::from_millis(200)).is_err(),
            "a completed transport must not deliver a second completion"
        );
    }

    /// resume is idempotent, and cancelling a finished task is a no-op.
    #[test]
    fn resume_is_idempotent_and_late_cancel_is_ignored() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let (tx, rx) = mpsc::channel();
        let task = DataTask::new(
            move |_token| {
                counted.fetch_add(1, Ordering::AcqRel);
                7u32
            },
            move |completion| {
                tx.send(matches!(completion, Completion::Finished(7)))
                    .unwrap();
            },
        );
        assert!(task.resume());
        assert!(!task.resume(), "second resume must be a no-op");
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        task.wait();
        assert_eq!(task.state(), TaskState::Completed);
        assert!(
            !task.cancel(),
            "cancel after completion must report no change"
        );
        assert_eq!(calls.load(Ordering::Acquire), 1);
        assert_eq!(task.state(), TaskState::Completed);
    }

    /// A real connection failure reaches the owner as a transport error, not
    /// as a hang or a bogus success: the loopback port is closed before resume.
    #[test]
    fn connection_refused_is_delivered_as_an_error() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener); // nothing is listening on this port any more
        let (tx, rx) = mpsc::channel();
        let task = DataTask::new(
            move |_token| {
                execute_http(
                    &HttpRequest::get(format!("http://{addr}/gone")),
                    NetworkPolicy {
                        allow_local_network: true,
                    },
                )
            },
            move |completion| {
                let text = match completion {
                    Completion::Finished(result) => format!("finished:{}", body_of(&result)),
                    Completion::Cancelled => "cancelled".to_string(),
                };
                tx.send(text).unwrap();
            },
        );
        assert!(task.resume());
        let delivered = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        task.wait();
        assert!(
            delivered.starts_with("finished:error: network I/O error"),
            "unexpected delivery: {delivered}"
        );
        assert_eq!(task.state(), TaskState::Completed);
    }

    /// Status line and headers of a real response survive the task wrapper.
    #[test]
    fn status_and_headers_survive_a_real_round_trip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request);
            socket
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope",
                )
                .unwrap();
        });
        let (tx, rx) = mpsc::channel();
        let task = DataTask::new(
            move |_token| {
                execute_http(
                    &HttpRequest::get(format!("http://{addr}/missing")),
                    NetworkPolicy {
                        allow_local_network: true,
                    },
                )
            },
            move |completion| {
                let text = match completion {
                    Completion::Finished(Ok(response)) => format!(
                        "{}|{}|{}",
                        response.status_code,
                        response
                            .headers
                            .get("content-type")
                            .cloned()
                            .unwrap_or_default(),
                        String::from_utf8_lossy(&response.body)
                    ),
                    Completion::Finished(Err(error)) => format!("error:{error}"),
                    Completion::Cancelled => "cancelled".to_string(),
                };
                tx.send(text).unwrap();
            },
        );
        assert!(task.resume());
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            "404|text/plain|nope"
        );
        task.wait();
        server.join().unwrap();
    }

    /// Eight threads race to resume the same suspended task: exactly one wins
    /// and the transport runs once.
    #[test]
    fn concurrent_resume_starts_the_transport_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let (tx, rx) = mpsc::channel();
        let task = Arc::new(DataTask::new(
            move |_token| {
                counted.fetch_add(1, Ordering::AcqRel);
                "once".to_string()
            },
            move |completion| {
                tx.send(matches!(completion, Completion::Finished(ref v) if v == "once"))
                    .unwrap();
            },
        ));
        let mut racers = Vec::new();
        for _ in 0..8 {
            let task = task.clone();
            racers.push(std::thread::spawn(move || task.resume()));
        }
        let winners = racers
            .into_iter()
            .map(|racer| racer.join().unwrap())
            .filter(|started| *started)
            .count();
        assert_eq!(winners, 1, "exactly one resume may start the task");
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
        task.wait();
        assert_eq!(calls.load(Ordering::Acquire), 1);
        assert_eq!(task.state(), TaskState::Completed);
    }

    /// Two threads cancelling at once still produce a single completion.
    #[test]
    fn concurrent_cancel_delivers_exactly_once() {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release = Mutex::new(release_rx);
        let deliveries = Arc::new(AtomicUsize::new(0));
        let counted = deliveries.clone();
        let task = Arc::new(DataTask::new(
            move |_token| {
                release.lock().unwrap().recv().unwrap();
                "late".to_string()
            },
            move |completion| {
                counted.fetch_add(1, Ordering::AcqRel);
                assert!(matches!(completion, Completion::Cancelled));
            },
        ));
        assert!(task.resume());
        let mut racers = Vec::new();
        for _ in 0..4 {
            let task = task.clone();
            racers.push(std::thread::spawn(move || task.cancel()));
        }
        let winners = racers
            .into_iter()
            .map(|racer| racer.join().unwrap())
            .filter(|started| *started)
            .count();
        assert_eq!(winners, 1, "only one cancel may win the transition");
        release_tx.send(()).unwrap();
        task.wait();
        assert_eq!(deliveries.load(Ordering::Acquire), 1);
        assert_eq!(task.state(), TaskState::Cancelled);
    }

    /// Throughput and correctness over many real requests: 24 tasks against a
    /// loopback server, every one delivering its own body.
    #[test]
    fn many_real_requests_all_deliver() {
        const COUNT: usize = 24;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..COUNT {
                let (mut socket, _) = listener.accept().unwrap();
                let mut request = [0u8; 1024];
                let _ = socket.read(&mut request);
                let request = String::from_utf8_lossy(&request);
                let path = request
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .trim_start_matches('/')
                    .to_string();
                let body = format!("body-{path}");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes());
            }
        });

        let started = std::time::Instant::now();
        let mut tasks = Vec::new();
        for index in 0..COUNT {
            let (tx, rx) = mpsc::channel();
            let task = DataTask::new(
                move |_token| {
                    execute_http(
                        &HttpRequest::get(format!("http://{addr}/{index}")),
                        NetworkPolicy {
                            allow_local_network: true,
                        },
                    )
                },
                move |completion| {
                    let text = match completion {
                        Completion::Finished(result) => body_of(&result),
                        Completion::Cancelled => "cancelled".to_string(),
                    };
                    let _ = tx.send(text);
                },
            );
            assert!(task.resume(), "task {index} must start");
            tasks.push((index, task, rx));
        }
        for (index, task, rx) in &tasks {
            let body = rx.recv_timeout(Duration::from_secs(20)).unwrap();
            assert_eq!(body, format!("body-{index}"), "task {index} wrong body");
            task.wait();
            assert_eq!(task.state(), TaskState::Completed);
        }
        let elapsed = started.elapsed();
        eprintln!(
            "[t004-measure] real_requests={COUNT} elapsed_ms={} per_request_us={}",
            elapsed.as_millis(),
            elapsed.as_micros() / COUNT as u128
        );
        server.join().unwrap();
    }
}
