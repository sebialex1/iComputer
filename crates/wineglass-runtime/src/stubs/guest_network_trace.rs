//! Opt-in BSD result diagnostics. No guest arguments, memory or endpoint
//! details are read; even a repeated readiness query produces bounded output.

use super::{GuestWaitResult, StubOutcome};
use std::{
    fmt,
    sync::{Arc, Mutex},
};

/// Always-on failure diagnostics for the guest network stubs. Not gated on an
/// environment variable, because a guest app cannot set one and a device log
/// otherwise shows nothing when a request dies. One line per distinct
/// failure, capped, and only errno-class detail: no guest names, endpoints,
/// or payload bytes.
static FAILURES: Mutex<Vec<String>> = Mutex::new(Vec::new());
const MAX_FAILURE_LINES: usize = 16;

pub(super) fn failure(describe: impl FnOnce() -> String) {
    let message = describe();
    let Ok(mut seen) = FAILURES.lock() else {
        return;
    };
    if seen.len() >= MAX_FAILURE_LINES || seen.iter().any(|line| line == &message) {
        return;
    }
    seen.push(message.clone());
    drop(seen);
    eprintln!("[wineglass:guest-net] {message}");
}

/// One-shot progress marks for the guest network path.
///
/// Failures alone cannot explain a request that produces no result, because a
/// request can also stop before it ever fails: no socket, no connect, or a
/// stream that closes early. These marks say how far a session actually got,
/// each printed once, with byte counts only - never endpoints or payload.
static MARKS: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
const MAX_MARKS: usize = 8;

pub(super) fn mark(name: &'static str) {
    let Ok(mut seen) = MARKS.lock() else {
        return;
    };
    if seen.len() >= MAX_MARKS || seen.contains(&name) {
        return;
    }
    seen.push(name);
    drop(seen);
    eprintln!("[wineglass:guest-net] {name}");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Dns,
    Connect,
    Select,
    Poll,
}
impl Op {
    fn from_symbol(symbol: &str) -> Option<Self> {
        let symbol = symbol.strip_prefix('_').unwrap_or(symbol);
        let canonical = symbol.strip_suffix("$NOCANCEL").unwrap_or(symbol);
        Some(match canonical {
            "getaddrinfo" if canonical == symbol => Self::Dns,
            "connect" => Self::Connect,
            "select" => Self::Select,
            "poll" => Self::Poll,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Dns => "getaddrinfo",
            Self::Connect => "connect",
            Self::Select => "select",
            Self::Poll => "poll",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Event {
    op: Op,
    main: bool,
    state: Status,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Returned { value: i32, errno: Option<u32> },
    Parked,
    Resumed { value: i32, errno: Option<u32> },
}

impl fmt::Display for Event {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            out,
            "{} thread={} ",
            self.op.name(),
            if self.main { "main" } else { "worker" }
        )?;
        let (phase, value, errno) = match self.state {
            Status::Returned { value, errno } => ("return", value, errno),
            Status::Resumed { value, errno } => ("resume", value, errno),
            Status::Parked => return out.write_str("status=parked"),
        };
        write!(out, "status={phase} value={value}")?;
        if let Some(errno) = errno {
            write!(out, " errno={errno}")?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Budget([Vec<Event>; 4]);
impl Budget {
    fn admit(&mut self, event: Event) -> bool {
        let history = &mut self.0[event.op as usize];
        if history.len() >= 12 || history.contains(&event) {
            return false;
        }
        history.push(event);
        true
    }
}

#[derive(Clone, Default)]
pub(super) struct Trace(Option<Arc<Mutex<Budget>>>);

impl Trace {
    pub(super) fn from_env() -> Self {
        Self(
            (std::env::var_os("WINEGLASS_GUEST_NETWORK_TRACE").as_deref()
                == Some(std::ffi::OsStr::new("1")))
            .then(|| Arc::new(Mutex::new(Budget::default()))),
        )
    }

    fn log(&self, event: Event) {
        if self
            .0
            .as_ref()
            .is_some_and(|budget| budget.lock().unwrap().admit(event))
        {
            eprintln!("[wineglass:guest-net] {event}");
        }
    }

    pub(super) fn observe(&self, symbol: &str, main: bool, outcome: &mut StubOutcome) {
        if self.0.is_none() {
            return;
        }
        let Some(op) = Op::from_symbol(symbol) else {
            return;
        };
        let state = match outcome {
            StubOutcome::Return(value) => Status::Returned {
                value: *value as i32,
                errno: None,
            },
            StubOutcome::ReturnWithErrno { value, errno } => Status::Returned {
                value: *value as i32,
                errno: Some(*errno),
            },
            StubOutcome::GuestWait(wait) => {
                let trace = self.clone();
                wait.observe_completion(move |result| {
                    let state = match result {
                        GuestWaitResult::Return(value) => Status::Resumed {
                            value: value as i32,
                            errno: None,
                        },
                        GuestWaitResult::Errno(errno) => Status::Resumed {
                            value: -1,
                            errno: Some(errno),
                        },
                        GuestWaitResult::Pending => return,
                    };
                    trace.log(Event { op, main, state });
                });
                Status::Parked
            }
            _ => return,
        };
        self.log(Event { op, main, state });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guest_network_trace_only_matches_exact_audited_imports() {
        for (symbol, expected) in [
            ("_getaddrinfo", Op::Dns),
            ("connect", Op::Connect),
            ("_select$NOCANCEL", Op::Select),
            ("_poll", Op::Poll),
        ] {
            assert_eq!(Op::from_symbol(symbol), Some(expected));
        }
        for symbol in [
            "send",
            "__connect",
            "poll.example.com",
            "connect:443",
            "select$unknown",
        ] {
            assert_eq!(Op::from_symbol(symbol), None);
        }
    }

    #[test]
    fn guest_network_trace_budget_preserves_first_distinct_statuses_without_flooding() {
        let start = Event {
            op: Op::Connect,
            main: true,
            state: Status::Returned {
                value: -1,
                errno: Some(36),
            },
        };
        let mut budget = Budget::default();
        assert!(budget.admit(start));
        assert!(!budget.admit(start));
        assert!(budget.admit(Event {
            main: false,
            ..start
        }));
        let get = |n| Event {
            op: Op::Poll,
            main: false,
            state: Status::Resumed {
                value: n,
                errno: None,
            },
        };
        assert!(budget.admit(Event {
            op: Op::Select,
            main: false,
            state: Status::Parked
        }));
        for n in 0..12 {
            assert!(budget.admit(get(n)));
        }
        assert!(!budget.admit(get(12)));
        assert!(budget.admit(Event {
            op: Op::Dns,
            ..start
        }));
    }
}
