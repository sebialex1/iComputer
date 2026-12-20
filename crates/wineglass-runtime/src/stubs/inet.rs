//! Pure-computation `inet_pton` / `inet_ntop` with Darwin address-family numbers.
use super::{stub_handler, StubOutcome, StubRegistry};
use std::net::{Ipv4Addr, Ipv6Addr};

const AF_INET: u64 = 2;
const AF_INET6: u64 = 30;
const EAFNOSUPPORT: i32 = 47;
const ENOSPC: i32 = 28;

pub(super) fn install(reg: &mut StubRegistry) {
    // int inet_pton(int af, const char *src, void *dst): 1 ok, 0 bad text, -1 bad family.
    reg.register(
        "inet_pton",
        stub_handler(|a, mem, _| {
            let af = a.args[0] & 0xffff_ffff;
            let Ok(text) = mem.read_cstring(a.args[1], 128) else {
                return StubOutcome::Return(0);
            };
            let bytes: Vec<u8> = match af {
                AF_INET => match text.parse::<Ipv4Addr>() {
                    Ok(ip) => ip.octets().to_vec(),
                    Err(_) => return StubOutcome::Return(0),
                },
                AF_INET6 => match text.parse::<Ipv6Addr>() {
                    Ok(ip) => ip.octets().to_vec(),
                    Err(_) => return StubOutcome::Return(0),
                },
                _ => return StubOutcome::Return(u64::MAX & 0xffff_ffff),
            };
            if mem.write_bytes(a.args[2], &bytes).is_err() {
                return StubOutcome::Return(u64::MAX & 0xffff_ffff);
            }
            StubOutcome::Return(1)
        }),
    );
    // const char *inet_ntop(int af, const void *src, char *dst, socklen_t size).
    reg.register(
        "inet_ntop",
        stub_handler(|a, mem, _| {
            let af = a.args[0] & 0xffff_ffff;
            let text = match af {
                AF_INET => match mem.read_bytes(a.args[1], 4) {
                    Ok(b) => Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string(),
                    Err(_) => return StubOutcome::Return(0),
                },
                AF_INET6 => match mem.read_bytes(a.args[1], 16) {
                    Ok(b) => Ipv6Addr::from(<[u8; 16]>::try_from(&b[..]).unwrap()).to_string(),
                    Err(_) => return StubOutcome::Return(0),
                },
                _ => {
                    let _ = EAFNOSUPPORT;
                    return StubOutcome::Return(0);
                }
            };
            let mut out = text.into_bytes();
            out.push(0);
            if (out.len() as u64) > (a.args[3] & 0xffff_ffff) {
                let _ = ENOSPC;
                return StubOutcome::Return(0);
            }
            if mem.write_bytes(a.args[2], &out).is_err() {
                return StubOutcome::Return(0);
            }
            StubOutcome::Return(a.args[2])
        }),
    );
}
