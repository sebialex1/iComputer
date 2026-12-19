//! Guest-side pthread attribute records for Darwin arm64. This stores requests
//! in guest memory; applying them to thread creation is the scheduler's job.

use super::{stub_handler, GuestMemory, StubOutcome, StubRegistry};

// The public LP64 pthread_attr_t is an 8-byte signature plus 56 opaque bytes.
// Offsets/values follow Darwin libpthread's LP64 pthread_attr_s. Host libc
// constants and the emulator's 4 KiB backing pages do not define this ABI.
const ATTR_SIZE: usize = 64;
const SIGNATURE: u64 = 0x5448_4441;
const STACK_OFFSET: u64 = 24;
const PARAM_OFFSET: u64 = 32;
const FLAGS_OFFSET: u64 = 40;
const JOINABLE: u8 = 1;
const DETACHED: u8 = 2;
const INHERIT_SCHED: u8 = 1;
pub(crate) const SCHED_OTHER: u8 = 1;
const SCHED_RR: u8 = 2;
const SCHED_FIFO: u8 = 4;
const SCHED_SET: u32 = 1 << 24;
const POLICY_SET: u32 = 1 << 26;
const CPU_PERCENT_SET: u32 = 1 << 27;
const DEFAULT_GUARD_PAGE: u32 = 1 << 28;
const DEFAULT_FLAGS: u32 = (JOINABLE as u32)
    | ((INHERIT_SCHED as u32) << 8)
    | ((SCHED_OTHER as u32) << 16)
    | DEFAULT_GUARD_PAGE;
const IOS_PAGE_SIZE: u64 = 16 * 1024;
const DEFAULT_STACK_SIZE: u64 = 512 * 1024;
const EINVAL: u64 = 22;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PthreadAttrs {
    pub stack_size: u64,
    pub detached: bool,
    pub policy: u8,
    /// None means no explicit priority was requested.
    pub priority: Option<i32>,
}

fn require_record(mem: &GuestMemory, addr: u64) -> Result<(), u64> {
    if addr != 0
        && mem.is_mapped(addr, ATTR_SIZE as u64)
        && mem.read_u64(addr).ok() == Some(SIGNATURE)
    {
        Ok(())
    } else {
        Err(EINVAL)
    }
}

fn valid_stack_size(size: u64) -> bool {
    size >= IOS_PAGE_SIZE && size & (IOS_PAGE_SIZE - 1) == 0
}

/// Read effective thread settings at creation time. A null attr pointer means
/// a joinable thread with the default stack and inherited scheduling.
pub(crate) fn read(mem: &GuestMemory, addr: u64) -> Result<PthreadAttrs, u64> {
    if addr == 0 {
        return Ok(PthreadAttrs {
            stack_size: DEFAULT_STACK_SIZE,
            detached: false,
            policy: SCHED_OTHER,
            priority: None,
        });
    }

    require_record(mem, addr)?;
    let stack_size = mem.read_u64(addr + STACK_OFFSET).map_err(|_| EINVAL)?;
    let flags = mem.read_u32(addr + FLAGS_OFFSET).map_err(|_| EINVAL)?;
    let detach_state = flags as u8;
    let policy = (flags >> 16) as u8;
    if !matches!(detach_state, JOINABLE | DETACHED)
        || !matches!(policy, SCHED_OTHER | SCHED_RR | SCHED_FIFO)
        || (stack_size != 0 && !valid_stack_size(stack_size))
    {
        return Err(EINVAL);
    }
    let priority = if flags & SCHED_SET != 0 {
        Some(mem.read_u32(addr + PARAM_OFFSET).map_err(|_| EINVAL)? as i32)
    } else {
        None
    };
    Ok(PthreadAttrs {
        stack_size: if stack_size == 0 {
            DEFAULT_STACK_SIZE
        } else {
            stack_size
        },
        detached: detach_state == DETACHED,
        policy,
        priority,
    })
}

fn init(mem: &mut GuestMemory, addr: u64, _: u64) -> Result<(), u64> {
    if addr == 0 {
        return Err(EINVAL);
    }
    // Zero stack size is the default-stack sentinel; stack address, explicit
    // scheduling, and unsupported QoS fields start unset.
    let mut record = [0; ATTR_SIZE];
    record[..8].copy_from_slice(&SIGNATURE.to_le_bytes());
    record[FLAGS_OFFSET as usize..FLAGS_OFFSET as usize + 4]
        .copy_from_slice(&DEFAULT_FLAGS.to_le_bytes());
    mem.write_bytes(addr, &record).map_err(|_| EINVAL)
}

fn destroy(mem: &mut GuestMemory, addr: u64, _: u64) -> Result<(), u64> {
    require_record(mem, addr)?;
    mem.write_u64(addr, 0).map_err(|_| EINVAL)
}

fn set_detach(mem: &mut GuestMemory, addr: u64, value: u64) -> Result<(), u64> {
    require_record(mem, addr)?;
    let state = value as u32;
    if state != u32::from(JOINABLE) && state != u32::from(DETACHED) {
        return Err(EINVAL);
    }
    let flags = mem.read_u32(addr + FLAGS_OFFSET).map_err(|_| EINVAL)?;
    mem.write_u32(addr + FLAGS_OFFSET, (flags & !0xff) | state)
        .map_err(|_| EINVAL)
}

fn set_policy(mem: &mut GuestMemory, addr: u64, value: u64) -> Result<(), u64> {
    require_record(mem, addr)?;
    let policy = u8::try_from(value as u32).map_err(|_| EINVAL)?;
    if !matches!(policy, SCHED_OTHER | SCHED_RR | SCHED_FIFO) {
        return Err(EINVAL);
    }
    let mut flags = mem.read_u32(addr + FLAGS_OFFSET).map_err(|_| EINVAL)?;
    if policy == SCHED_OTHER {
        flags &= !CPU_PERCENT_SET;
    }
    mem.write_u32(
        addr + FLAGS_OFFSET,
        (flags & !(0xff << 16)) | (u32::from(policy) << 16) | POLICY_SET,
    )
    .map_err(|_| EINVAL)
}

fn set_param(mem: &mut GuestMemory, addr: u64, param: u64) -> Result<(), u64> {
    require_record(mem, addr)?;
    if param == 0 {
        return Err(EINVAL);
    }
    // Darwin sched_param stores a signed 32-bit priority and four opaque
    // bytes. Darwin copies both without validating policy/priority at setter time.
    let bytes = mem.read_u64(param).map_err(|_| EINVAL)?;
    let flags = mem.read_u32(addr + FLAGS_OFFSET).map_err(|_| EINVAL)?;
    mem.write_u64(addr + PARAM_OFFSET, bytes)
        .map_err(|_| EINVAL)?;
    mem.write_u32(addr + FLAGS_OFFSET, flags | SCHED_SET)
        .map_err(|_| EINVAL)
}

fn set_stack_size(mem: &mut GuestMemory, addr: u64, size: u64) -> Result<(), u64> {
    require_record(mem, addr)?;
    if !valid_stack_size(size) {
        return Err(EINVAL);
    }
    mem.write_u64(addr + STACK_OFFSET, size).map_err(|_| EINVAL)
}

pub(super) fn install(reg: &mut StubRegistry) {
    type Operation = fn(&mut GuestMemory, u64, u64) -> Result<(), u64>;
    let ops: [(&str, Operation); 6] = [
        ("pthread_attr_init", init),
        ("pthread_attr_destroy", destroy),
        ("pthread_attr_setdetachstate", set_detach),
        ("pthread_attr_setschedpolicy", set_policy),
        ("pthread_attr_setschedparam", set_param),
        ("pthread_attr_setstacksize", set_stack_size),
    ];
    for (name, op) in ops {
        reg.register(
            name,
            stub_handler(move |args, mem, _| {
                StubOutcome::Return(op(mem, args.args[0], args.args[1]).err().unwrap_or(0))
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ATTR: u64 = 0x1040;
    const PARAM: u64 = 0x1090;

    fn fixture() -> (StubRegistry, GuestMemory) {
        let mut registry = StubRegistry::new();
        install(&mut registry);
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        (registry, mem)
    }

    fn call(
        registry: &mut StubRegistry,
        mem: &mut GuestMemory,
        name: &str,
        attr: u64,
        arg: u64,
    ) -> u64 {
        match registry.dispatch(name, [attr, arg, 0, 0, 0, 0, 0, 0], 0, 0, 0, mem) {
            Some(StubOutcome::Return(code)) => code,
            result => panic!("{name} did not return a pthread status: {result:?}"),
        }
    }

    #[test]
    fn pthread_attr_init_resets_only_the_darwin_record() {
        let (mut registry, mut mem) = fixture();
        mem.write_bytes(ATTR - 1, &[0xa5; 66]).unwrap();

        assert_eq!(
            call(&mut registry, &mut mem, "_pthread_attr_init", ATTR, 0),
            0
        );
        assert_eq!(mem.read_u64(ATTR).unwrap(), 0x5448_4441);
        assert_eq!(mem.read_bytes(ATTR - 1, 1).unwrap(), [0xa5]);
        assert_eq!(mem.read_bytes(ATTR + 64, 1).unwrap(), [0xa5]);
        assert_eq!(mem.read_bytes(ATTR + 52, 12).unwrap(), [0; 12]);

        let defaults = read(&mem, 0).unwrap();
        assert_eq!(read(&mem, ATTR).unwrap(), defaults);
        assert_eq!(defaults.stack_size, 512 * 1024);
        assert!(!defaults.detached);
        assert_eq!(defaults.policy, 1);
        assert_eq!(defaults.priority, None);
    }

    #[test]
    fn pthread_attr_setters_store_values_and_destroy_invalidates_the_record() {
        let (mut registry, mut mem) = fixture();
        assert_eq!(
            call(&mut registry, &mut mem, "pthread_attr_init", ATTR, 0),
            0
        );

        for (name, value) in [
            ("_pthread_attr_setdetachstate", 2),
            ("_pthread_attr_setschedpolicy", 4),
            ("_pthread_attr_setstacksize", 0x10_0000),
        ] {
            assert_eq!(call(&mut registry, &mut mem, name, ATTR, value), 0);
        }
        let param = [0xfe, 0xff, 0xff, 0xff, 11, 0, 0, 0];
        mem.write_bytes(PARAM, &param).unwrap();
        assert_eq!(
            call(
                &mut registry,
                &mut mem,
                "_pthread_attr_setschedparam",
                ATTR,
                PARAM
            ),
            0
        );
        assert_eq!(mem.read_bytes(ATTR + 32, 8).unwrap(), param);
        let attrs = read(&mem, ATTR).unwrap();
        assert!(attrs.detached);
        assert_eq!(attrs.policy, 4);
        assert_eq!(attrs.priority, Some(-2));
        assert_eq!(attrs.stack_size, 0x10_0000);
        // Only the guest bytes carry state; no address- or host-thread-local map.
        let copy = mem.read_bytes(ATTR, 64).unwrap();
        mem.write_bytes(0x1100, &copy).unwrap();
        assert_eq!(read(&mem, 0x1100).unwrap(), attrs);

        assert_eq!(
            call(&mut registry, &mut mem, "_pthread_attr_destroy", ATTR, 0),
            0
        );
        assert_eq!(read(&mem, ATTR), Err(22));
        assert_eq!(
            call(&mut registry, &mut mem, "_pthread_attr_destroy", ATTR, 0),
            22
        );
        assert_eq!(
            call(&mut registry, &mut mem, "pthread_attr_init", ATTR, 0),
            0
        );
        assert_eq!(read(&mem, ATTR), read(&mem, 0));
    }

    #[test]
    fn pthread_attr_rejects_bad_inputs_without_partial_writes() {
        let (mut registry, mut mem) = fixture();
        assert_eq!(
            call(
                &mut registry,
                &mut mem,
                "pthread_attr_setdetachstate",
                ATTR,
                2
            ),
            22
        );
        assert_eq!(call(&mut registry, &mut mem, "pthread_attr_init", 0, 0), 22);
        assert_eq!(
            call(&mut registry, &mut mem, "pthread_attr_init", 0x1ff8, 0),
            22
        );
        assert_eq!(mem.read_u64(0x1ff8).unwrap(), 0);
        assert_eq!(
            call(&mut registry, &mut mem, "pthread_attr_init", ATTR, 0),
            0
        );

        let before = mem.read_bytes(ATTR, 64).unwrap();
        for (name, value) in [
            ("pthread_attr_setdetachstate", 0),
            ("pthread_attr_setschedpolicy", 3),
            ("pthread_attr_setstacksize", 0x1000),
            ("pthread_attr_setstacksize", 0x5000),
            ("pthread_attr_setschedparam", 0),
            ("pthread_attr_setschedparam", 0x1ffc),
        ] {
            assert_eq!(
                call(&mut registry, &mut mem, name, ATTR, value),
                22,
                "{name}"
            );
        }
        assert_eq!(mem.read_bytes(ATTR, 64).unwrap(), before);
    }
}
