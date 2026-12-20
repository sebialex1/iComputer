//! Darwin socket entry points that no other module provides. Each returns a
//! Darwin errno (never a host one) instead of leaving the import unresolved.
//! Only registers names that are still free, so a real provider wins.
use super::{stub_handler, GuestMemory, StubOutcome, StubRegistry};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[path = "guest_tcp_ca_bundle.rs"]
pub mod ca_bundle;

const ENXIO: u32 = 6;
const EACCES: u32 = 13;
const ENOTTY: u32 = 25;
const ENOTSUP: u32 = 45;
const EAFNOSUPPORT: u32 = 47;

fn fail(errno: u32) -> StubOutcome {
    StubOutcome::ReturnWithErrno {
        value: u64::MAX,
        errno,
    }
}

// Darwin <netdb.h> EAI_* values and Apple Libc messages.
fn gai_message(code: i32) -> &'static str {
    match code {
        0 => "Success",
        1 => "Address family for hostname not supported",
        2 => "Temporary failure in name resolution",
        3 => "Invalid value for ai_flags",
        4 => "Non-recoverable failure in name resolution",
        5 => "ai_family not supported",
        6 => "Memory allocation failure",
        7 => "No address associated with hostname",
        8 => "nodename nor servname provided, or not known",
        9 => "servname not supported for ai_socktype",
        10 => "ai_socktype not supported",
        11 => "System error returned in errno",
        12 => "Invalid value for hints",
        13 => "Resolved protocol is unknown",
        14 => "Argument buffer overflow",
        _ => "Unknown error",
    }
}

pub(super) fn install(reg: &mut StubRegistry) {
    let mut add = |name: &str, handler| {
        if reg.registered_handler(name).is_none() {
            reg.register(name, handler);
        }
    };
    // No listening/binding/datagram/AF_UNIX pairs in the mediated guest.
    for name in ["listen", "bind", "socketpair", "sendmsg", "recvmsg"] {
        let errno = if matches!(name, "bind" | "listen") {
            EACCES
        } else {
            EAFNOSUPPORT
        };
        add(name, stub_handler(move |_, _, _| fail(errno)));
    }
    // Stream sockets are connected; sendto/recvfrom on them are not offered.
    add("sendto", stub_handler(|_, _, _| fail(ENOTSUP)));
    add("recvfrom", stub_handler(|_, _, _| fail(ENOTSUP)));
    // curl uses fcntl(O_NONBLOCK) on Darwin; ioctl(FIONBIO) is not offered.
    add("ioctl", stub_handler(|_, _, _| fail(ENOTTY)));
    // int getifaddrs(struct ifaddrs **): empty list.
    add(
        "getifaddrs",
        stub_handler(|a, mem: &mut GuestMemory, _| {
            if a.args[0] == 0 || mem.write_u64(a.args[0], 0).is_err() {
                return fail(14);
            }
            StubOutcome::Return(0)
        }),
    );
    add(
        "freeifaddrs",
        stub_handler(|_, _, _| StubOutcome::Return(0)),
    );
    add(
        "if_nametoindex",
        stub_handler(|_, _, _| StubOutcome::ReturnWithErrno {
            value: 0,
            errno: ENXIO,
        }),
    );
    add(
        "if_indextoname",
        stub_handler(|_, _, _| StubOutcome::Return(0)),
    );
    // OpenSSL's OPENSSL_issetugid() gates getenv(OPENSSL_CONF/SSL_CERT_*);
    // the guest is never setuid.
    add("issetugid", stub_handler(|_, _, _| StubOutcome::Return(0)));
    // Signal masks: single mediated process, nothing is ever blocked.
    // int sigprocmask(int, const sigset_t *, sigset_t *); old set = empty.
    for name in ["sigprocmask", "pthread_sigmask"] {
        add(
            name,
            stub_handler(|a, mem: &mut GuestMemory, _| {
                if a.args[2] != 0 && mem.write_u32(a.args[2], 0).is_err() {
                    return fail(14);
                }
                StubOutcome::Return(0)
            }),
        );
    }
    // const char *gai_strerror(int): static guest strings, cached per code.
    let cache: Arc<Mutex<HashMap<i32, u64>>> = Arc::default();
    add(
        "gai_strerror",
        stub_handler(move |a, mem: &mut GuestMemory, _| {
            let code = a.args[0] as i32;
            let mut cache = cache.lock().unwrap();
            if let Some(&ptr) = cache.get(&code) {
                return StubOutcome::Return(ptr);
            }
            let mut text = gai_message(code).as_bytes().to_vec();
            text.push(0);
            let Some(ptr) = mem.allocate_scratch(text.len() as u64) else {
                return StubOutcome::Return(0);
            };
            if mem.write_bytes(ptr, &text).is_err() {
                return StubOutcome::Return(0);
            }
            cache.insert(code, ptr);
            StubOutcome::Return(ptr)
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(
        reg: &mut StubRegistry,
        mem: &mut GuestMemory,
        name: &str,
        args: [u64; 8],
    ) -> StubOutcome {
        reg.dispatch(name, args, 0, 0, 0, mem)
            .unwrap_or_else(|| panic!("missing {name}"))
    }

    fn setup() -> (StubRegistry, GuestMemory) {
        let mut reg = StubRegistry::new();
        install(&mut reg);
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        (reg, mem)
    }

    #[test]
    fn unsupported_calls_fail_with_darwin_errno() {
        let (mut reg, mut mem) = setup();
        assert_eq!(call(&mut reg, &mut mem, "bind", [0; 8]), fail(EACCES));
        assert_eq!(call(&mut reg, &mut mem, "listen", [0; 8]), fail(EACCES));
        assert_eq!(
            call(&mut reg, &mut mem, "socketpair", [0; 8]),
            fail(EAFNOSUPPORT)
        );
        assert_eq!(call(&mut reg, &mut mem, "sendto", [0; 8]), fail(ENOTSUP));
        assert_eq!(call(&mut reg, &mut mem, "ioctl", [0; 8]), fail(ENOTTY));
    }

    #[test]
    fn getifaddrs_returns_empty_list() {
        let (mut reg, mut mem) = setup();
        mem.write_u64(0x1000, 0xdead).unwrap();
        let mut args = [0; 8];
        args[0] = 0x1000;
        assert_eq!(
            call(&mut reg, &mut mem, "getifaddrs", args),
            StubOutcome::Return(0)
        );
        assert_eq!(mem.read_u64(0x1000).unwrap(), 0);
    }

    #[test]
    fn gai_strerror_is_cached_nul_terminated_text() {
        let (mut reg, mut mem) = setup();
        let mut args = [0; 8];
        args[0] = 8;
        let StubOutcome::Return(ptr) = call(&mut reg, &mut mem, "gai_strerror", args) else {
            panic!()
        };
        assert_eq!(
            mem.read_cstring(ptr, 128).unwrap(),
            "nodename nor servname provided, or not known"
        );
        assert_eq!(
            call(&mut reg, &mut mem, "gai_strerror", args),
            StubOutcome::Return(ptr)
        );
    }

    #[test]
    fn openssl_probes_are_benign() {
        let (mut reg, mut mem) = setup();
        assert_eq!(
            call(&mut reg, &mut mem, "issetugid", [0; 8]),
            StubOutcome::Return(0)
        );
        mem.write_u32(0x1000, 0xffff).unwrap();
        let mut args = [0; 8];
        args[2] = 0x1000;
        assert_eq!(
            call(&mut reg, &mut mem, "sigprocmask", args),
            StubOutcome::Return(0)
        );
        assert_eq!(mem.read_u32(0x1000).unwrap(), 0);
        assert_eq!(
            call(&mut reg, &mut mem, "pthread_sigmask", [0; 8]),
            StubOutcome::Return(0)
        );
    }

    #[test]
    fn existing_handler_is_not_replaced() {
        let mut reg = StubRegistry::new();
        reg.register("bind", stub_handler(|_, _, _| StubOutcome::Return(7)));
        install(&mut reg);
        let mut mem = GuestMemory::new();
        assert_eq!(
            call(&mut reg, &mut mem, "bind", [0; 8]),
            StubOutcome::Return(7)
        );
    }
}
