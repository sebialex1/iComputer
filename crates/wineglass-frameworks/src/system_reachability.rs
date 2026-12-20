//! Reachability estimates guest routing status without contacting the target.
use super::{stub_handler, FrameworkState, GuestMemory, StubOutcome, StubRegistry};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REACHABLE: u32 = 1 << 1;
const DEFAULT_MODE: u32 = 0x5300_0000;
const COMMON_MODES: u32 = 0x5300_0008;
const FIRST_REFERENCE: u64 = 0x5301_0000;
const MAX_TARGETS: usize = 64;
const MAX_NOTIFIERS: usize = 8;
const OS_STATUS_TTL: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug)]
enum Target {
    Address(IpAddr),
    UnresolvedName,
}

impl Target {
    fn address(addr: IpAddr) -> Self {
        Self::Address(match addr {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(addr, IpAddr::V4),
            _ => addr,
        })
    }

    fn from_sockaddr(mem: &GuestMemory, base: u64) -> Option<Self> {
        if base == 0 {
            return None;
        }
        let header = mem.read_bytes(base, 2).ok()?;
        // Darwin stores sin_len before sin_family; a guest that zeroes the
        // struct but sets the family still names a concrete address family.
        match (header[0], header[1]) {
            (16 | 0, 2) => {
                let b = mem.read_bytes(base, 16).ok()?;
                Some(Self::address(Ipv4Addr::new(b[4], b[5], b[6], b[7]).into()))
            }
            (28 | 0, 30) => {
                let b = mem.read_bytes(base, 28).ok()?;
                let ip = Ipv6Addr::from(<[u8; 16]>::try_from(&b[8..24]).ok()?);
                // iOS interface scope IDs are not Windows interface indices.
                if b[24..28] != [0; 4] {
                    Some(Self::UnresolvedName)
                } else {
                    Some(Self::address(ip.into()))
                }
            }
            _ => None,
        }
    }

    fn from_name(mem: &GuestMemory, base: u64) -> Option<Self> {
        if base == 0 {
            return None;
        }
        let mut bytes = Vec::new();
        for offset in 0..=1024u64 {
            let b = mem.read_bytes(base.checked_add(offset)?, 1).ok()?[0];
            if b == 0 {
                let s = std::str::from_utf8(&bytes).ok()?;
                if s.is_empty() {
                    return None;
                }
                return Some(
                    s.parse::<IpAddr>()
                        .map_or(Self::UnresolvedName, Self::address),
                );
            }
            if b.is_ascii_control() || b.is_ascii_whitespace() {
                return None;
            }
            bytes.push(b);
        }
        None
    }
}

#[derive(Clone, Copy, Debug)]
struct BorrowedCallback {
    imp: u64,
    info: u64,
}

impl BorrowedCallback {
    fn read(mem: &GuestMemory, imp: u64, ctx: u64) -> Option<Self> {
        if imp & 3 != 0 || !mem.is_mapped(imp, 4) {
            return None;
        }
        if ctx == 0 {
            return Some(Self { imp, info: 0 });
        }
        // iOS LP64 layout: version, info, retain, release, copyDescription.
        let bytes = mem.read_bytes(ctx, 40).ok()?;
        if bytes[..8] != [0; 8] || bytes[16..] != [0; 24] {
            // Callback-owned contexts require invoking the guest's ownership
            // functions. Never claim to retain one we don't support.
            return None;
        }
        Some(Self {
            imp,
            info: u64::from_le_bytes(bytes[8..16].try_into().ok()?),
        })
    }
}

#[derive(Clone, Debug)]
struct Reference {
    target: Target,
    retains: u32,
    callback: Option<BorrowedCallback>,
    modes: u8,
    next_poll: f64,
    last_flags: Option<u32>,
    sampled: Option<(Instant, Option<u32>)>,
}

impl Reference {
    fn flags(&mut self, offline: bool, permit_local: bool) -> Option<u32> {
        if offline {
            return Some(0);
        }
        let address = match self.target {
            Target::Address(address) => address,
            // A hostname is never resolved here (no DNS); report it as
            // reachable when either default route exists, as iOS does for
            // an online device, instead of failing GetFlags outright.
            Target::UnresolvedName => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        };
        if !address.is_unspecified()
            && !permit_local
            && wineglass_host::net::is_restricted_ip(address)
        {
            return Some(0);
        }
        let now = Instant::now();
        if let Some((at, status)) = self.sampled {
            if now.duration_since(at) < OS_STATUS_TTL {
                return status;
            }
        }
        let routed = match (self.target, wineglass_host::reachability::has_route(address)) {
            (Target::UnresolvedName, Some(false) | None) => {
                wineglass_host::reachability::has_route(IpAddr::V6(Ipv6Addr::UNSPECIFIED))
            }
            (_, r) => r,
        };
        let status = routed.map(|routable| {
            if routable {
                REACHABLE
            } else {
                0
            }
        });
        self.sampled = Some((now, status));
        status
    }
}

#[derive(Clone, Debug)]
pub(super) struct Reachability {
    entries: BTreeMap<u64, Reference>,
    next: u64,
}

impl Default for Reachability {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            next: FIRST_REFERENCE,
        }
    }
}

impl Reachability {
    fn create(&mut self, target: Target) -> Option<u64> {
        if self.entries.len() >= MAX_TARGETS || self.next >= 0x5400_0000 {
            return None;
        }
        let id = self.next;
        self.next += 8;
        self.entries.insert(
            id,
            Reference {
                target,
                retains: 1,
                callback: None,
                modes: 0,
                next_poll: 0.0,
                last_flags: None,
                sampled: None,
            },
        );
        Some(id)
    }

    fn retain(&mut self, id: u64) -> bool {
        if let Some(reference) = self.entries.get_mut(&id) {
            reference.retains = reference.retains.saturating_add(1);
            true
        } else {
            false
        }
    }

    fn release(&mut self, id: u64) -> bool {
        let Some(reference) = self.entries.get_mut(&id) else {
            return false;
        };
        reference.retains -= 1;
        if reference.retains == 0 {
            // All schedules and borrowed-context references expire with it.
            self.entries.remove(&id);
        }
        true
    }

    fn schedule(&mut self, id: u64, mode: u8) -> bool {
        let count = self.entries.values().filter(|r| r.modes != 0).count();
        let Some(reference) = self.entries.get_mut(&id) else {
            return false;
        };
        if reference.modes == 0 && count >= MAX_NOTIFIERS {
            return false;
        }
        if reference.modes == 0 {
            reference.next_poll = 0.0;
            reference.last_flags = None;
        }
        reference.modes |= mode;
        true
    }

    fn unschedule(&mut self, id: u64, mode: u8) -> bool {
        let Some(reference) = self.entries.get_mut(&id) else {
            return false;
        };
        if reference.modes & mode == 0 {
            return false;
        }
        reference.modes &= !mode;
        true
    }
}

pub struct GuestReachabilityCall {
    pub imp: u64,
    pub args: [u64; 3],
}

impl FrameworkState {
    /// This queues no callbacks; the CLI pulls one at a time between guest
    /// events so a callback can release, replace, or unschedule another target.
    pub fn prepare_reachability_callback(&mut self, time: f64) -> Option<GuestReachabilityCall> {
        for (&handle, reference) in &mut self.reachability.entries {
            if reference.modes == 0 || time < reference.next_poll {
                continue;
            }
            let Some(callback) = reference.callback else {
                continue;
            };
            reference.next_poll = time + OS_STATUS_TTL.as_secs_f64();
            let Some(flags) =
                reference.flags(self.offline, self.network_policy.allow_local_network)
            else {
                continue;
            };
            if reference.last_flags != Some(flags) {
                reference.last_flags = Some(flags);
                return Some(GuestReachabilityCall {
                    imp: callback.imp,
                    args: [handle, flags as u64, callback.info],
                });
            }
        }
        None
    }

    pub fn has_reachability_notifiers(&self) -> bool {
        self.reachability
            .entries
            .values()
            .any(|r| r.modes != 0 && r.callback.is_some())
    }
}

#[derive(Default)]
struct FlagTrace(u8);

impl FlagTrace {
    fn observe(&mut self, flags: Option<u32>) -> Option<(&'static str, u8)> {
        let (bit, status, returned) = match flags {
            None => (1, "unknown", 0),
            Some(flags) if flags & REACHABLE != 0 => (2, "route-present", 1),
            Some(_) => (4, "not-reachable", 1),
        };
        if self.0 & bit != 0 {
            return None;
        }
        self.0 |= bit;
        Some((status, returned))
    }
}

pub(super) fn install(reg: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    reg.register_data_word_u32("kCFRunLoopDefaultMode", DEFAULT_MODE);
    reg.register_data_word_u32("kCFRunLoopCommonModes", COMMON_MODES);
    for op in [
        "SCNetworkReachabilityCreateWithAddress",
        "SCNetworkReachabilityCreateWithName",
        "SCNetworkReachabilityGetFlags",
        "SCNetworkReachabilitySetCallback",
        "SCNetworkReachabilityScheduleWithRunLoop",
        "SCNetworkReachabilityUnscheduleFromRunLoop",
        "CFRunLoopGetCurrent",
        "CFRunLoopGetMain",
        "CFRelease",
        "CFRetain",
    ] {
        let previous = reg.registered_handler(op);
        // One bounded line per result class, so a device log proves what the
        // guest's synchronous reachability check actually saw. There is no
        // environment on Android to switch a trace on.
        let mut flags_trace = (op == "SCNetworkReachabilityGetFlags").then(FlagTrace::default);
        let state = Arc::clone(&state);
        reg.register(
            op,
            stub_handler(move |a, mem, stdout| {
                let [x, y, z, ..] = a.args;
                let mut s = state.lock().unwrap();
                let result = match op {
                    "SCNetworkReachabilityCreateWithAddress"
                    | "SCNetworkReachabilityCreateWithName" => {
                        let target = if op == "SCNetworkReachabilityCreateWithAddress" {
                            Target::from_sockaddr(mem, y)
                        } else {
                            Target::from_name(mem, y)
                        };
                        target.and_then(|t| s.reachability.create(t)).unwrap_or(0)
                    }
                    "SCNetworkReachabilityGetFlags" => {
                        let delivered = if y == 0 || !mem.is_mapped(y, 4) {
                            None
                        } else {
                            let (offline, local) = (s.offline, s.network_policy.allow_local_network);
                            s.reachability
                                .entries
                                .get_mut(&x)
                                .and_then(|r| r.flags(offline, local))
                                .filter(|&flags| mem.write_u32(y, flags).is_ok())
                        };
                        if let Some((class, returned)) = flags_trace.as_mut().and_then(|t| t.observe(delivered)) {
                            eprintln!("[wineglass:reachability-net] GetFlags result={returned} class={class}");
                        }
                        u64::from(delivered.is_some())
                    }
                    "SCNetworkReachabilitySetCallback" => {
                        let Some(r) = s.reachability.entries.get_mut(&x) else {
                            return StubOutcome::Return(0);
                        };
                        r.callback = if y == 0 {
                            None
                        } else {
                            let Some(callback) = BorrowedCallback::read(mem, y, z) else {
                                return StubOutcome::Return(0);
                            };
                            Some(callback)
                        };
                        r.next_poll = 0.0;
                        r.last_flags = None;
                        1
                    }
                    "CFRunLoopGetCurrent" | "CFRunLoopGetMain" => {
                        if op == "CFRunLoopGetCurrent" && !a.on_main_thread {
                            return StubOutcome::Return(0);
                        }
                        if let Some(id) = s.main_run_loop {
                            id
                        } else {
                            let id = s.objc.alloc_object("NSRunLoop");
                            s.main_run_loop = Some(id);
                            id
                        }
                    }
                    "SCNetworkReachabilityScheduleWithRunLoop"
                    | "SCNetworkReachabilityUnscheduleFromRunLoop" => {
                        if y == 0 || s.main_run_loop != Some(y) {
                            return StubOutcome::Return(0);
                        }
                        let mode = match z {
                            z if z == u64::from(DEFAULT_MODE) => 1,
                            z if z == u64::from(COMMON_MODES) => 2,
                            _ => return StubOutcome::Return(0),
                        };
                        if op == "SCNetworkReachabilityScheduleWithRunLoop" {
                            s.reachability.schedule(x, mode) as u64
                        } else {
                            s.reachability.unschedule(x, mode) as u64
                        }
                    }
                    "CFRelease" | "CFRetain" => {
                        let owned = if op == "CFRelease" {
                            s.reachability.release(x)
                        } else {
                            s.reachability.retain(x)
                        };
                        if !owned {
                            // Preserve CoreGraphics and other existing CF cleanup.
                            drop(s);
                            if let Some(handler) = &previous {
                                return handler.lock().unwrap()(a, mem, stdout);
                            }
                        }
                        if op == "CFRelease" {
                            0
                        } else {
                            x
                        }
                    }
                    _ => unreachable!(),
                };
                StubOutcome::Return(result)
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use crate::{install_framework_stubs, FrameworkState, GuestMemory, StubOutcome, StubRegistry};
    use std::sync::{Arc, Mutex};

    fn call(r: &mut StubRegistry, m: &mut GuestMemory, symbol: &str, a: [u64; 3]) -> u64 {
        match r.dispatch(symbol, [a[0], a[1], a[2], 0, 0, 0, 0, 0], 0, 0, 0, m) {
            Some(StubOutcome::Return(value)) => value,
            result => panic!("{symbol}: unexpected {result:?}"),
        }
    }

    fn setup(offline: bool) -> (StubRegistry, GuestMemory) {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        state.lock().unwrap().offline = offline;
        let mut r = StubRegistry::with_builtins();
        install_framework_stubs(&mut r, state);
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 0x1000);
        (r, m)
    }

    #[test]
    fn reachability_flags_report_offline_and_write_exactly_one_darwin_u32() {
        let (mut r, mut m) = setup(true);
        m.write_bytes(0x1000, &[16, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
        let h = call(
            &mut r,
            &mut m,
            "_SCNetworkReachabilityCreateWithAddress",
            [0, 0x1000, 0],
        );
        assert_ne!(h, 0);
        m.write_bytes(0x1100, &[0xa5; 8]).unwrap();
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_SCNetworkReachabilityGetFlags",
                [h, 0x1102, 0]
            ),
            1
        );
        assert_eq!(
            m.read_bytes(0x1100, 8).unwrap(),
            [0xa5, 0xa5, 0, 0, 0, 0, 0xa5, 0xa5]
        );
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_SCNetworkReachabilityGetFlags",
                [h, 0x1fff, 0]
            ),
            0
        );
    }

    #[test]
    fn reachability_trace_reports_each_result_class_once_without_a_target() {
        use super::{FlagTrace, REACHABLE};
        let mut trace = FlagTrace::default();
        for (flags, status) in [
            (None, ("unknown", 0)),
            (Some(0), ("not-reachable", 1)),
            (Some(REACHABLE), ("route-present", 1)),
        ] {
            assert_eq!(trace.observe(flags), Some(status));
            assert_eq!(trace.observe(flags), None);
        }
    }

    #[test]
    fn reachability_refcounts_own_only_created_handles() {
        let (mut r, mut m) = setup(true);
        m.write_bytes(0x1000, b"example.invalid\0").unwrap();
        let h = call(
            &mut r,
            &mut m,
            "_SCNetworkReachabilityCreateWithName",
            [0, 0x1000, 0],
        );
        assert_ne!(h, 0);
        assert_eq!(call(&mut r, &mut m, "_CFRetain", [h, 0, 0]), h);
        call(&mut r, &mut m, "_CFRelease", [h, 0, 0]);
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_SCNetworkReachabilityGetFlags",
                [h, 0x1100, 0]
            ),
            1
        );
        call(&mut r, &mut m, "_CFRelease", [h, 0, 0]);
        m.write_u32(0x1100, 0xa5a5a5a5).unwrap();
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_SCNetworkReachabilityGetFlags",
                [h, 0x1100, 0]
            ),
            0
        );
        assert_eq!(m.read_u32(0x1100).unwrap(), 0xa5a5a5a5);
    }

    #[test]
    fn reachability_unresolved_hostname_is_not_assumed_reachable() {
        let (mut r, mut m) = setup(false);
        m.write_bytes(0x1000, b"example.invalid\0").unwrap();
        let h = call(
            &mut r,
            &mut m,
            "_SCNetworkReachabilityCreateWithName",
            [0, 0x1000, 0],
        );
        assert_ne!(h, 0);
        m.write_u32(0x1100, 0xabcdef01).unwrap();
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_SCNetworkReachabilityGetFlags",
                [h, 0x1100, 0]
            ),
            0
        );
        assert_eq!(m.read_u32(0x1100).unwrap(), 0xabcdef01);
    }

    #[test]
    fn reachability_callback_delivers_only_on_the_scheduled_guest_run_loop() {
        use wineglass_runtime::{CpuState, Machine};
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        state.lock().unwrap().offline = true;
        let mut r = StubRegistry::with_builtins();
        install_framework_stubs(&mut r, state.clone());
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 0x1000);
        const ADDRESS: u64 = 0x1000;
        const CONTEXT: u64 = 0x1100;
        const CALLBACK: u64 = 0x1200;
        const RESULT: u64 = 0x1300;
        m.write_bytes(ADDRESS, &[16, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])
            .unwrap();
        m.write_u64(CONTEXT + 8, RESULT).unwrap();
        // Preserve the actual ARM64 callback args to guest memory, then ret:
        // stp x0, x1, [x2]; str x2, [x2,#16]; ret.
        m.write_u32(CALLBACK, 0xa900_0440).unwrap();
        m.write_u32(CALLBACK + 4, 0xf900_0842).unwrap();
        m.write_u32(CALLBACK + 8, 0xd65f_03c0).unwrap();

        let h = call(
            &mut r,
            &mut m,
            "_SCNetworkReachabilityCreateWithAddress",
            [0, ADDRESS, 0],
        );
        assert_ne!(h, 0);
        let loop_id = call(&mut r, &mut m, "_CFRunLoopGetCurrent", [0; 3]);
        assert_ne!(loop_id, 0);
        let mode = u64::from(r.data_word_u32("_kCFRunLoopDefaultMode").unwrap());
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_SCNetworkReachabilitySetCallback",
                [h, CALLBACK, CONTEXT]
            ),
            1
        );
        assert!(state
            .lock()
            .unwrap()
            .prepare_reachability_callback(0.0)
            .is_none());
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_SCNetworkReachabilityScheduleWithRunLoop",
                [h, loop_id + 8, mode]
            ),
            0
        );
        assert_eq!(
            call(
                &mut r,
                &mut m,
                "_SCNetworkReachabilityScheduleWithRunLoop",
                [h, loop_id, mode]
            ),
            1
        );
        let cb = state
            .lock()
            .unwrap()
            .prepare_reachability_callback(0.0)
            .unwrap();
        let mut guest = Machine::new(CpuState::new(CALLBACK, 0), m, r, Vec::new());
        guest
            .call_guest_callback(cb.imp, &cb.args, &[], 32)
            .unwrap();
        assert_eq!(guest.memory.read_u64(RESULT).unwrap(), h);
        assert_eq!(guest.memory.read_u64(RESULT + 8).unwrap(), 0);
        assert_eq!(guest.memory.read_u64(RESULT + 16).unwrap(), RESULT);
        assert!(state
            .lock()
            .unwrap()
            .prepare_reachability_callback(2.0)
            .is_none());

        assert_eq!(
            call(
                &mut guest.stubs,
                &mut guest.memory,
                "_SCNetworkReachabilityUnscheduleFromRunLoop",
                [h, loop_id, mode]
            ),
            1
        );
        assert!(!state.lock().unwrap().has_reachability_notifiers());
        guest.memory.write_u64(CONTEXT + 16, CALLBACK).unwrap();
        assert_eq!(
            call(
                &mut guest.stubs,
                &mut guest.memory,
                "_SCNetworkReachabilitySetCallback",
                [h, CALLBACK, CONTEXT]
            ),
            0
        );
        call(&mut guest.stubs, &mut guest.memory, "_CFRelease", [h, 0, 0]);
        assert!(state
            .lock()
            .unwrap()
            .prepare_reachability_callback(4.0)
            .is_none());
    }
}
