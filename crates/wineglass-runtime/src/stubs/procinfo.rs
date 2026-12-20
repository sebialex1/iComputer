//! Process-identity, signal, time and string helpers for Darwin AArch64 guests.
//!
//! Signals are never delivered: handlers are only recorded so that `signal`
//! and `sigaction` can report the previously installed one. `sigsetjmp` and
//! `siglongjmp` share the existing `setjmp`/`longjmp` jump-buffer machinery.
//! `basename` of an empty path returns the (empty) input pointer because there
//! is no static guest buffer to hold ".".
use super::{stub_handler, GuestMemory, StubOutcome, StubRegistry};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

const PID: u64 = 4242;
const UID: u64 = 501;
const GID: u64 = 20;
const EPERM: u32 = 1;
const ECHILD: u32 = 10;
const ERANGE: u64 = 34;
const MAX_STR: usize = 4096;
const NEG1: u64 = u64::MAX;

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// (sec, min, hour, mday, mon0, year-1900, wday, yday, isdst)
fn broken_down(t: i64) -> [i32; 9] {
    let days = t.div_euclid(86_400);
    let rem = t.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    let wday = (days + 4).rem_euclid(7);
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    const CUM: [i64; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let yday = CUM[(m - 1) as usize] + d - 1 + i64::from(leap && m > 2);
    [
        (rem % 60) as i32,
        (rem / 60 % 60) as i32,
        (rem / 3600) as i32,
        d as i32,
        (m - 1) as i32,
        (y - 1900) as i32,
        wday as i32,
        yday as i32,
        0,
    ]
}

fn write_cstr(mem: &mut GuestMemory, addr: u64, s: &str) -> bool {
    let mut b = s.as_bytes().to_vec();
    b.push(0);
    mem.write_bytes(addr, &b).is_ok()
}

fn strtok_r(mem: &mut GuestMemory, s: u64, delim: u64, save: u64) -> u64 {
    let Ok(delims) = mem.read_cstring(delim, MAX_STR) else {
        return 0;
    };
    let delims = delims.as_bytes().to_vec();
    let mut p = if s != 0 {
        s
    } else {
        match mem.read_u64(save) {
            Ok(v) => v,
            Err(_) => return 0,
        }
    };
    if p == 0 {
        return 0;
    }
    loop {
        match mem.read_u8(p) {
            Ok(0) | Err(_) => {
                let _ = mem.write_u64(save, p);
                return 0;
            }
            Ok(c) if delims.contains(&c) => p += 1,
            Ok(_) => break,
        }
    }
    let start = p;
    loop {
        match mem.read_u8(p) {
            Ok(0) | Err(_) => {
                let _ = mem.write_u64(save, p);
                return start;
            }
            Ok(c) if delims.contains(&c) => {
                let _ = mem.write_bytes(p, &[0]);
                let _ = mem.write_u64(save, p + 1);
                return start;
            }
            Ok(_) => p += 1,
        }
    }
}

fn basename(mem: &mut GuestMemory, path: u64) -> u64 {
    if path == 0 {
        return 0;
    }
    let Ok(s) = mem.read_cstring(path, MAX_STR) else {
        return 0;
    };
    let b = s.as_bytes();
    if b.is_empty() {
        return path;
    }
    let mut end = b.len();
    while end > 1 && b[end - 1] == b'/' {
        end -= 1;
    }
    if end == 1 && b[0] == b'/' {
        return path;
    }
    if end < b.len() {
        let _ = mem.write_bytes(path + end as u64, &[0]);
    }
    let start = b[..end]
        .iter()
        .rposition(|&c| c == b'/')
        .map_or(0, |i| i + 1);
    path + start as u64
}

mod sysinfo;

/// Operations implemented by the cooperative scheduler (cpu/pthreads/*).
const SCHEDULER_OPS: &[&str] = &[
    "pthread_cond_timedwait",
    "pthread_cond_timedwait_relative_np",
    "pthread_main_np",
    "pthread_getname_np",
    "pthread_once",
    "pthread_rwlock_init",
    "pthread_rwlock_destroy",
    "pthread_rwlock_rdlock",
    "pthread_rwlock_tryrdlock",
    "pthread_rwlock_wrlock",
    "pthread_rwlock_trywrlock",
    "pthread_rwlock_unlock",
    "os_unfair_lock_lock",
    "os_unfair_lock_trylock",
    "os_unfair_lock_unlock",
    "dispatch_queue_create",
    "dispatch_queue_create_with_target",
    "dispatch_queue_attr_make_with_qos_class",
    "dispatch_queue_attr_make_initially_inactive",
    "dispatch_get_main_queue",
    "dispatch_get_global_queue",
    "dispatch_queue_get_label",
    "dispatch_retain",
    "dispatch_release",
    "dispatch_suspend",
    "dispatch_resume",
    "dispatch_activate",
    "dispatch_set_target_queue",
    "dispatch_async",
    "dispatch_async_f",
    "dispatch_barrier_async",
    "dispatch_barrier_async_f",
    "dispatch_after",
    "dispatch_after_f",
    "dispatch_sync",
    "dispatch_sync_f",
    "dispatch_barrier_sync",
    "dispatch_barrier_sync_f",
    "dispatch_once",
    "dispatch_apply",
    "dispatch_apply_f",
    "dispatch_group_create",
    "dispatch_group_enter",
    "dispatch_group_leave",
    "dispatch_group_wait",
    "dispatch_group_async",
    "dispatch_group_async_f",
    "dispatch_group_notify",
    "dispatch_group_notify_f",
    "dispatch_semaphore_create",
    "dispatch_semaphore_wait",
    "dispatch_semaphore_signal",
];

pub(super) fn install(reg: &mut StubRegistry) {
    for name in SCHEDULER_OPS {
        reg.register(name, stub_handler(|_, _, _| StubOutcome::Pthread));
    }
    sysinfo::install(reg);
    // Attribute objects only need to exist; the scheduler ignores them.
    for name in [
        "pthread_condattr_init",
        "pthread_condattr_destroy",
        "pthread_condattr_setpshared",
        "pthread_mutexattr_setpshared",
        "pthread_mutexattr_setprotocol",
        "sched_yield",
        "os_unfair_lock_assert_owner",
        "os_unfair_lock_assert_not_owner",
    ] {
        reg.register(name, stub_handler(|_, _, _| StubOutcome::Return(0)));
    }
    reg.register(
        "pthread_mutexattr_gettype",
        stub_handler(|a, mem, _| {
            let ok = a.args[0] != 0 && a.args[1] != 0;
            match (ok, mem.read_u32(a.args[0])) {
                (true, Ok(kind)) if kind <= 2 && mem.write_u32(a.args[1], kind).is_ok() => {
                    StubOutcome::Return(0)
                }
                _ => StubOutcome::Return(22),
            }
        }),
    );
    for (name, v) in [
        ("getpid", PID),
        ("getuid", UID),
        ("geteuid", UID),
        ("getgid", GID),
        ("getegid", GID),
        ("alarm", 0),
    ] {
        reg.register(name, stub_handler(move |_, _, _| StubOutcome::Return(v)));
    }

    reg.register(
        "getpwuid_r",
        stub_handler(|a, mem, _| {
            let (uid, pwd, buf, len, result) =
                (a.args[0], a.args[1], a.args[2], a.args[3], a.args[4]);
            let _ = mem.write_u64(result, 0);
            let strings: [&str; 5] = ["mobile", "*", "", "Mobile User", "/var/mobile"];
            let shell = "/bin/sh";
            let need: usize = strings.iter().map(|s| s.len() + 1).sum::<usize>() + shell.len() + 1;
            if (len as usize) < need {
                return StubOutcome::Return(ERANGE);
            }
            let mut addrs = [0u64; 6];
            let mut cur = buf;
            for (i, s) in strings.iter().chain(std::iter::once(&shell)).enumerate() {
                addrs[i] = cur;
                if !write_cstr(mem, cur, s) {
                    return StubOutcome::Return(0);
                }
                cur += s.len() as u64 + 1;
            }
            let ok = mem.write_u64(pwd, addrs[0]).is_ok()
                && mem.write_u64(pwd + 8, addrs[1]).is_ok()
                && mem.write_u32(pwd + 16, uid as u32).is_ok()
                && mem.write_u32(pwd + 20, GID as u32).is_ok()
                && mem.write_u64(pwd + 24, 0).is_ok()
                && mem.write_u64(pwd + 32, addrs[2]).is_ok()
                && mem.write_u64(pwd + 40, addrs[3]).is_ok()
                && mem.write_u64(pwd + 48, addrs[4]).is_ok()
                && mem.write_u64(pwd + 56, addrs[5]).is_ok()
                && mem.write_u64(pwd + 64, 0).is_ok();
            if ok {
                let _ = mem.write_u64(result, pwd);
            }
            StubOutcome::Return(0)
        }),
    );

    reg.register(
        "gethostname",
        stub_handler(|a, mem, _| {
            let (buf, len) = (a.args[0], a.args[1] as usize);
            if len < 10 || !write_cstr(mem, buf, "localhost") {
                return StubOutcome::Return(NEG1);
            }
            StubOutcome::Return(0)
        }),
    );

    let handlers: Arc<Mutex<HashMap<u64, u64>>> = Arc::default();
    let h = handlers.clone();
    reg.register(
        "signal",
        stub_handler(move |a, _, _| {
            let mut t = h.lock().unwrap();
            StubOutcome::Return(t.insert(a.args[0], a.args[1]).unwrap_or(0))
        }),
    );
    let h = handlers;
    reg.register(
        "sigaction",
        stub_handler(move |a, mem, _| {
            let (sig, act, old) = (a.args[0], a.args[1], a.args[2]);
            let mut t = h.lock().unwrap();
            let prev = t.get(&sig).copied().unwrap_or(0);
            if old != 0 {
                let _ = mem.write_u64(old, prev);
                let _ = mem.write_u64(old + 8, 0);
            }
            if act != 0 {
                if let Ok(new) = mem.read_u64(act) {
                    t.insert(sig, new);
                }
            }
            StubOutcome::Return(0)
        }),
    );

    for name in ["sigsetjmp", "siglongjmp"] {
        reg.register(
            name,
            stub_handler(move |_, _, _| StubOutcome::JumpBuffer(name == "siglongjmp")),
        );
    }

    reg.register(
        "kill",
        stub_handler(|a, _, _| {
            if a.args[1] as u32 == 0 {
                StubOutcome::Return(0)
            } else {
                StubOutcome::ReturnWithErrno {
                    value: NEG1,
                    errno: EPERM,
                }
            }
        }),
    );
    reg.register(
        "waitpid",
        stub_handler(|_, _, _| StubOutcome::ReturnWithErrno {
            value: NEG1,
            errno: ECHILD,
        }),
    );

    reg.register(
        "gmtime_r",
        stub_handler(|a, mem, _| {
            let (tp, out) = (a.args[0], a.args[1]);
            let Ok(t) = mem.read_u64(tp) else {
                return StubOutcome::Return(0);
            };
            let f = broken_down(t as i64);
            for (i, v) in f.iter().enumerate() {
                if mem.write_u32(out + 4 * i as u64, *v as u32).is_err() {
                    return StubOutcome::Return(0);
                }
            }
            let ok = mem.write_u32(out + 36, 0).is_ok()
                && mem.write_u64(out + 40, 0).is_ok()
                && mem.write_u64(out + 48, 0).is_ok();
            StubOutcome::Return(if ok { out } else { 0 })
        }),
    );

    // gmtime (GeometryJump imports it): struct tm lives in a lazily mapped
    // per-process scratch page, like Darwin's static buffer.
    let gm_buf = Arc::new(Mutex::new(0u64));
    reg.register(
        "gmtime",
        stub_handler(move |a, mem, _| {
            let Ok(t) = mem.read_u64(a.args[0]) else {
                return StubOutcome::Return(0);
            };
            let mut slot = gm_buf.lock().unwrap();
            if *slot == 0 {
                match mem.allocate_scratch(56) {
                    Some(base) => *slot = base,
                    None => return StubOutcome::Return(0),
                }
            }
            let out = *slot;
            let f = broken_down(t as i64);
            let mut ok = true;
            for (i, v) in f.iter().enumerate() {
                ok &= mem.write_u32(out + 4 * i as u64, *v as u32).is_ok();
            }
            ok &= mem.write_u32(out + 36, 0).is_ok()
                && mem.write_u64(out + 40, 0).is_ok()
                && mem.write_u64(out + 48, 0).is_ok();
            StubOutcome::Return(if ok { out } else { 0 })
        }),
    );

    reg.register(
        "strtok_r",
        stub_handler(|a, mem, _| {
            StubOutcome::Return(strtok_r(mem, a.args[0], a.args[1], a.args[2]))
        }),
    );
    reg.register(
        "basename",
        stub_handler(|a, mem, _| StubOutcome::Return(basename(mem, a.args[0]))),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stubs::StubArgs;

    const BASE: u64 = 0x10000;

    fn call(reg: &StubRegistry, name: &str, args: &[u64], mem: &mut GuestMemory) -> StubOutcome {
        let mut a = [0u64; 8];
        a[..args.len()].copy_from_slice(args);
        let sa = StubArgs {
            name,
            args: a,
            fp: [0; 8],
            call_site: 0,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Default::default(),
        };
        let h = reg.registered_handler(name).expect(name);
        let mut g = h.lock().unwrap();
        (&mut *g)(&sa, mem, &mut Vec::new())
    }

    fn setup() -> (StubRegistry, GuestMemory) {
        let mut reg = StubRegistry::new();
        install(&mut reg);
        let mut mem = GuestMemory::new();
        mem.map_region(BASE, 0x4000);
        (reg, mem)
    }

    #[test]
    fn ids_and_misc() {
        let (reg, mut mem) = setup();
        assert_eq!(
            call(&reg, "getpid", &[], &mut mem),
            StubOutcome::Return(4242)
        );
        assert_eq!(
            call(&reg, "getuid", &[], &mut mem),
            StubOutcome::Return(501)
        );
        assert_eq!(
            call(&reg, "getegid", &[], &mut mem),
            StubOutcome::Return(20)
        );
        assert_eq!(
            call(&reg, "kill", &[1, 0], &mut mem),
            StubOutcome::Return(0)
        );
        assert_eq!(
            call(&reg, "waitpid", &[1, 0, 0], &mut mem),
            StubOutcome::ReturnWithErrno {
                value: NEG1,
                errno: 10
            }
        );
        call(&reg, "gethostname", &[BASE, 64], &mut mem);
        assert_eq!(mem.read_cstring(BASE, 64).unwrap(), "localhost");
    }

    #[test]
    fn signal_returns_previous() {
        let (reg, mut mem) = setup();
        assert_eq!(
            call(&reg, "signal", &[13, 1], &mut mem),
            StubOutcome::Return(0)
        );
        assert_eq!(
            call(&reg, "signal", &[13, 0], &mut mem),
            StubOutcome::Return(1)
        );
    }

    #[test]
    fn gmtime() {
        let (reg, mut mem) = setup();
        mem.write_u64(BASE, 1_700_000_000).unwrap();
        // 2023-11-14 22:13:20 UTC, Tuesday, yday 317
        assert_eq!(
            call(&reg, "gmtime_r", &[BASE, BASE + 64], &mut mem),
            StubOutcome::Return(BASE + 64)
        );
        let f: Vec<u32> = (0..9)
            .map(|i| mem.read_u32(BASE + 64 + 4 * i).unwrap())
            .collect();
        assert_eq!(f, vec![20, 13, 22, 14, 10, 123, 2, 317, 0]);
    }

    #[test]
    fn tok_and_basename() {
        let (reg, mut mem) = setup();
        mem.write_bytes(BASE, b",a,,bc,\0").unwrap();
        mem.write_bytes(BASE + 0x100, b",\0").unwrap();
        let save = BASE + 0x200;
        let StubOutcome::Return(t1) = call(&reg, "strtok_r", &[BASE, BASE + 0x100, save], &mut mem)
        else {
            panic!()
        };
        assert_eq!(mem.read_cstring(t1, 16).unwrap(), "a");
        let StubOutcome::Return(t2) = call(&reg, "strtok_r", &[0, BASE + 0x100, save], &mut mem)
        else {
            panic!()
        };
        assert_eq!(mem.read_cstring(t2, 16).unwrap(), "bc");
        assert_eq!(
            call(&reg, "strtok_r", &[0, BASE + 0x100, save], &mut mem),
            StubOutcome::Return(0)
        );

        let p = BASE + 0x300;
        mem.write_bytes(p, b"/usr/lib/foo.txt//\0").unwrap();
        let StubOutcome::Return(b) = call(&reg, "basename", &[p], &mut mem) else {
            panic!()
        };
        assert_eq!(mem.read_cstring(b, 16).unwrap(), "foo.txt");
    }

    #[test]
    fn pwuid() {
        let (reg, mut mem) = setup();
        let (pwd, buf, res) = (BASE, BASE + 0x100, BASE + 0x80);
        call(&reg, "getpwuid_r", &[501, pwd, buf, 256, res], &mut mem);
        assert_eq!(mem.read_u64(res).unwrap(), pwd);
        let name = mem.read_u64(pwd).unwrap();
        assert_eq!(mem.read_cstring(name, 16).unwrap(), "mobile");
        assert_eq!(mem.read_u32(pwd + 16).unwrap(), 501);
    }
}
