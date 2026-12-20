//! sysctl / sysctlbyname / sysconf / getpagesize with the values of a
//! plausible arm64 iPhone (iPhone 13, iOS 16.1). Read-only: writes fail EPERM.
use super::super::{stub_handler, GuestMemory, StubOutcome, StubRegistry};

const NEG1: u64 = u64::MAX;
const EPERM: u32 = 1;
const ENOENT: u32 = 2;
const ENOMEM: u32 = 12;
const EFAULT: u32 = 14;
const EINVAL: u32 = 22;
pub(super) const PAGE_SIZE: u64 = 16384;
const NCPU: i32 = 6;
const MEMSIZE: u64 = 4 * 1024 * 1024 * 1024;

enum Value {
    Str(&'static str),
    I32(i32),
    I64(i64),
    Raw(Vec<u8>),
}

fn boottime() -> Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let up = std::time::Duration::from_nanos(wineglass_host::monotonic_nanos());
    let boot = now.saturating_sub(up);
    let mut raw = Vec::with_capacity(16);
    raw.extend_from_slice(&(boot.as_secs() as i64).to_le_bytes());
    raw.extend_from_slice(&(boot.subsec_micros() as i64).to_le_bytes());
    Value::Raw(raw)
}

fn lookup(name: &str) -> Option<Value> {
    use Value::*;
    Some(match name {
        "hw.machine" | "hw.product" => Str("iPhone14,5"),
        "hw.model" => Str("D17AP"),
        "hw.targettype" => Str("D17"),
        "hw.ncpu" | "hw.activecpu" | "hw.physicalcpu" | "hw.physicalcpu_max" | "hw.logicalcpu"
        | "hw.logicalcpu_max" | "hw.availcpu" => I32(NCPU),
        "hw.packages" => I32(1),
        "hw.memsize" | "hw.physmem" | "hw.memsize_usable" => I64(MEMSIZE as i64),
        "hw.usermem" => I32((MEMSIZE * 3 / 4).min(i32::MAX as u64) as i32),
        "hw.pagesize" | "hw.pagesize32" | "vm.pagesize" => I64(PAGE_SIZE as i64),
        "hw.cachelinesize" => I64(64),
        "hw.l1icachesize" => I64(131_072),
        "hw.l1dcachesize" => I64(65_536),
        "hw.l2cachesize" => I64(4_194_304),
        "hw.tbfrequency" => I64(24_000_000),
        "hw.cputype" => I32(0x0100_000c),
        "hw.cpusubtype" => I32(2),
        "hw.cpu64bit_capable" | "hw.floatingpoint" | "hw.optional.floatingpoint"
        | "hw.optional.neon" | "hw.optional.neon_hpfp" | "hw.optional.neon_fp16"
        | "hw.optional.armv8_1_atomics" | "hw.optional.armv8_2_fhm"
        | "hw.optional.armv8_2_sha512" | "hw.optional.armv8_2_sha3" | "hw.optional.armv8_crc32"
        | "hw.optional.arm.FEAT_AES" | "hw.optional.arm.FEAT_PMULL" | "hw.optional.arm.FEAT_SHA1"
        | "hw.optional.arm.FEAT_SHA256" | "hw.optional.arm.FEAT_CRC32"
        | "hw.optional.arm.FEAT_LSE" | "hw.optional.arm.FEAT_FP16" => I32(1),
        "hw.optional.arm64" => I32(1),
        "hw.byteorder" => I32(1234),
        "hw.cpufamily" => I32(0xda33_d83du32 as i32), // Avalanche/Blizzard (A15)
        "hw.cpufrequency" | "hw.cpufrequency_max" | "hw.busfrequency" => return None, // absent on iOS
        "kern.ostype" => Str("Darwin"),
        "kern.osrelease" => Str("22.1.0"),
        "kern.osversion" => Str("20B82"),
        "kern.osproductversion" => Str("16.1"),
        "kern.version" => Str(
            "Darwin Kernel Version 22.1.0: Sun Oct  9 20:14:30 PDT 2022; root:xnu-8792.41.9~2/RELEASE_ARM64_T8110",
        ),
        "kern.hostname" => Str("localhost"),
        "kern.osrevision" => I32(199_506),
        "kern.maxproc" => I32(2000),
        "kern.maxfiles" => I32(12_288),
        "kern.maxfilesperproc" => I32(10_240),
        "kern.argmax" => I32(1_048_576),
        "kern.maxvnodes" => I32(32_768),
        "kern.ngroups" => I32(16),
        "kern.boottime" => boottime(),
        _ => return None,
    })
}

/// Map a numeric MIB to its symbolic name for the supported entries.
fn mib_name(mib: &[i32]) -> Option<&'static str> {
    Some(match *mib {
        [1, 1] => "kern.ostype",
        [1, 2] => "kern.osrelease",
        [1, 3] => "kern.osrevision",
        [1, 4] => "kern.version",
        [1, 5] => "kern.maxvnodes",
        [1, 6] => "kern.maxproc",
        [1, 7] => "kern.maxfiles",
        [1, 8] => "kern.argmax",
        [1, 10] => "kern.hostname",
        [1, 21] => "kern.boottime",
        [1, 38] => "kern.maxfilesperproc",
        [1, 65] => "kern.osversion",
        [6, 1] => "hw.machine",
        [6, 2] => "hw.model",
        [6, 3] => "hw.ncpu",
        [6, 4] => "hw.byteorder",
        [6, 5] => "hw.physmem",
        [6, 6] => "hw.usermem",
        [6, 7] => "hw.pagesize",
        [6, 11] => "hw.floatingpoint",
        [6, 16] => "hw.cachelinesize",
        [6, 17] => "hw.l1icachesize",
        [6, 18] => "hw.l1dcachesize",
        [6, 20] => "hw.l2cachesize",
        [6, 23] => "hw.tbfrequency",
        [6, 24] => "hw.memsize",
        [6, 25] => "hw.availcpu",
        [6, 26] => "hw.targettype",
        [6, 27] => "hw.cputype",
        [6, 28] => "hw.cpusubtype",
        [6, 29] => "hw.cpu64bit_capable",
        [6, 30] => "hw.cpufamily",
        [2, 7] => "vm.pagesize",
        _ => return None,
    })
}

fn err(errno: u32) -> StubOutcome {
    StubOutcome::ReturnWithErrno { value: NEG1, errno }
}

fn encode(value: &Value) -> Vec<u8> {
    match value {
        Value::Str(s) => {
            let mut v = s.as_bytes().to_vec();
            v.push(0);
            v
        }
        Value::I32(v) => v.to_le_bytes().to_vec(),
        Value::I64(v) => v.to_le_bytes().to_vec(),
        Value::Raw(v) => v.clone(),
    }
}

/// Shared tail of sysctl/sysctlbyname. Follows the Darwin contract: a null
/// `oldp` only reports the size; a short buffer is filled as far as it goes,
/// the real size is written back, and ENOMEM is returned.
fn answer(
    mem: &mut GuestMemory,
    name: Option<&str>,
    oldp: u64,
    oldlenp: u64,
    newp: u64,
) -> StubOutcome {
    let Some(value) = name.and_then(lookup) else {
        return err(ENOENT);
    };
    if newp != 0 {
        return err(EPERM);
    }
    let bytes = encode(&value);
    if oldlenp == 0 {
        return if oldp == 0 {
            StubOutcome::Return(0)
        } else {
            err(EFAULT)
        };
    }
    let Ok(capacity) = mem.read_u64(oldlenp) else {
        return err(EFAULT);
    };
    if oldp == 0 {
        return if mem.write_u64(oldlenp, bytes.len() as u64).is_ok() {
            StubOutcome::Return(0)
        } else {
            err(EFAULT)
        };
    }
    // Callers commonly read the 64-bit page size into an int.
    let mut bytes = bytes;
    if capacity == 4 && bytes.len() == 8 && name.is_some_and(|n| n.ends_with("pagesize")) {
        bytes.truncate(4);
    }
    let fit = (capacity as usize).min(bytes.len());
    if mem.write_bytes(oldp, &bytes[..fit]).is_err()
        || mem.write_u64(oldlenp, bytes.len() as u64).is_err()
    {
        return err(EFAULT);
    }
    if fit < bytes.len() {
        err(ENOMEM)
    } else {
        StubOutcome::Return(0)
    }
}

fn sysconf(name: i32) -> Option<i64> {
    Some(match name {
        1 => 262_144,                        // _SC_ARG_MAX
        2 => 2_000,                          // _SC_CHILD_MAX
        3 => 100,                            // _SC_CLK_TCK
        4 => 16,                             // _SC_NGROUPS_MAX
        5 => 10_240,                         // _SC_OPEN_MAX
        29 => PAGE_SIZE as i64,              // _SC_PAGESIZE
        57 | 58 => i64::from(NCPU),          // _SC_NPROCESSORS_CONF / ONLN
        72 => 255,                           // _SC_HOST_NAME_MAX
        71 => 255,                           // _SC_LOGIN_NAME_MAX
        200 => (MEMSIZE / PAGE_SIZE) as i64, // _SC_PHYS_PAGES
        _ => return None,
    })
}

pub(super) fn install(reg: &mut StubRegistry) {
    reg.register(
        "sysctlbyname",
        stub_handler(|a, mem, _| {
            let Ok(name) = mem.read_cstring(a.args[0], 128) else {
                return err(EFAULT);
            };
            answer(mem, Some(&name), a.args[1], a.args[2], a.args[3])
        }),
    );
    reg.register(
        "sysctl",
        stub_handler(|a, mem, _| {
            let (mib, len) = (a.args[0], a.args[1] as u32);
            if mib == 0 || !(2..=24).contains(&len) {
                return err(EINVAL);
            }
            let mut words = Vec::new();
            for i in 0..u64::from(len) {
                match mem.read_u32(mib + 4 * i) {
                    Ok(w) => words.push(w as i32),
                    Err(_) => return err(EFAULT),
                }
            }
            answer(mem, mib_name(&words), a.args[2], a.args[3], a.args[4])
        }),
    );
    reg.register(
        "sysconf",
        stub_handler(|a, _, _| match sysconf(a.args[0] as i32) {
            Some(v) => StubOutcome::Return(v as u64),
            None => err(EINVAL),
        }),
    );
    reg.register(
        "getpagesize",
        stub_handler(|_, _, _| StubOutcome::Return(PAGE_SIZE)),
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
        mem.write_bytes(
            BASE,
            b"hw.machine\0hw.memsize\0hw.ncpu\0hw.nope\0kern.osversion\0",
        )
        .unwrap();
        (reg, mem)
    }

    #[test]
    fn string_int_and_quad_values() {
        let (reg, mut mem) = setup();
        let (out, len) = (BASE + 0x400, BASE + 0x300);
        mem.write_u64(len, 64).unwrap();
        assert_eq!(
            call(&reg, "sysctlbyname", &[BASE, out, len, 0, 0], &mut mem),
            StubOutcome::Return(0)
        );
        assert_eq!(mem.read_cstring(out, 32).unwrap(), "iPhone14,5");
        assert_eq!(mem.read_u64(len).unwrap(), 11);

        mem.write_u64(len, 8).unwrap();
        call(&reg, "sysctlbyname", &[BASE + 11, out, len, 0, 0], &mut mem);
        assert_eq!(mem.read_u64(out).unwrap(), 4 << 30);

        mem.write_u64(len, 4).unwrap();
        call(&reg, "sysctlbyname", &[BASE + 22, out, len, 0, 0], &mut mem);
        assert_eq!(mem.read_u32(out).unwrap(), 6);
    }

    #[test]
    fn size_probe_short_buffer_unknown_and_write() {
        let (reg, mut mem) = setup();
        let (out, len) = (BASE + 0x400, BASE + 0x300);
        mem.write_u64(len, 0).unwrap();
        assert_eq!(
            call(&reg, "sysctlbyname", &[BASE, 0, len, 0, 0], &mut mem),
            StubOutcome::Return(0)
        );
        assert_eq!(mem.read_u64(len).unwrap(), 11);
        mem.write_u64(len, 4).unwrap();
        assert_eq!(
            call(&reg, "sysctlbyname", &[BASE, out, len, 0, 0], &mut mem),
            err(ENOMEM)
        );
        assert_eq!(mem.read_u64(len).unwrap(), 11);
        assert_eq!(mem.read_bytes(out, 4).unwrap(), b"iPho");
        assert_eq!(
            call(&reg, "sysctlbyname", &[BASE + 30, out, len, 0, 0], &mut mem),
            err(ENOENT)
        );
        assert_eq!(
            call(&reg, "sysctlbyname", &[BASE, 0, 0, out, 4], &mut mem),
            err(EPERM)
        );
    }

    #[test]
    fn numeric_mib_and_sysconf() {
        let (reg, mut mem) = setup();
        let (mib, out, len) = (BASE + 0x200, BASE + 0x400, BASE + 0x300);
        mem.write_u32(mib, 6).unwrap();
        mem.write_u32(mib + 4, 3).unwrap();
        mem.write_u64(len, 4).unwrap();
        assert_eq!(
            call(&reg, "sysctl", &[mib, 2, out, len, 0, 0], &mut mem),
            StubOutcome::Return(0)
        );
        assert_eq!(mem.read_u32(out).unwrap(), 6);
        mem.write_u32(mib, 1).unwrap();
        mem.write_u32(mib + 4, 65).unwrap();
        mem.write_u64(len, 32).unwrap();
        call(&reg, "sysctl", &[mib, 2, out, len, 0, 0], &mut mem);
        assert_eq!(mem.read_cstring(out, 16).unwrap(), "20B82");
        assert_eq!(
            call(&reg, "sysconf", &[58], &mut mem),
            StubOutcome::Return(6)
        );
        assert_eq!(
            call(&reg, "sysconf", &[29], &mut mem),
            StubOutcome::Return(16384)
        );
        assert_eq!(call(&reg, "sysconf", &[9999], &mut mem), err(EINVAL));
        assert_eq!(
            call(&reg, "getpagesize", &[], &mut mem),
            StubOutcome::Return(16384)
        );
    }
}
