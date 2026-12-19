//! arm64 libc++ alternate String layout. Bytes are not required to be UTF-8.
use super::*;
use std::sync::{Arc, Mutex};

fn read(mem: &GuestMemory, obj: u64) -> Option<Vec<u8>> {
    let b = mem.read_bytes(obj, 24).ok()?;
    if b[23] & 128 == 0 {
        return (b[23] <= 22).then(|| b[..b[23] as usize].to_vec());
    }
    let n = mem.read_u64(obj + 8).ok()?;
    if n > HEAP_SIZE {
        return None;
    }
    mem.read_bytes(mem.read_u64(obj).ok()?, n as usize).ok()
}

fn assign(mem: &mut GuestMemory, heap: &mut HeapState, obj: u64, data: &[u8]) -> Option<()> {
    let old = mem.read_bytes(obj, 24).ok()?;
    let mut b = [0; 24];
    if data.len() <= 22 {
        b[..data.len()].copy_from_slice(data);
        b[23] = data.len() as u8;
    } else {
        let n = data.len() as u64;
        let cap = (n + 16) & !15;
        let p = heap.alloc(cap);
        if p == 0 {
            return None;
        }
        mem.write_bytes(p, data).ok()?;
        mem.write_bytes(p + n, &[0]).ok()?;
        b[..8].copy_from_slice(&p.to_le_bytes());
        b[8..16].copy_from_slice(&n.to_le_bytes());
        b[16..].copy_from_slice(&(cap | (1 << 63)).to_le_bytes());
    }
    if old[23] & 128 != 0 {
        heap.free(mem.read_u64(obj).ok()?);
    }
    mem.write_bytes(obj, &b).ok()
}

// Itanium ABI public, unambiguous base traversal. The object vptr points
// past offset-to-top and the dynamic type_info pointer.
fn dynamic_cast(a: &StubArgs, mem: &GuestMemory) -> Option<u64> {
    let [obj, source, target, ..] = a.args;
    let vptr = mem.read_u64(obj).ok()?;
    let top = obj.wrapping_add(mem.read_u64(vptr.checked_sub(16)?).ok()?);
    let ty = mem.read_u64(vptr - 8).ok()?;
    let mut pending = vec![(ty, top)];
    let mut seen = std::collections::HashSet::new();
    let mut found = None;
    while let Some((info, ptr)) = pending.pop() {
        if !seen.insert((info, ptr)) {
            continue;
        }
        if seen.len() > 256 || info > u64::MAX - 4096 {
            return None;
        }
        if info == target {
            if found.is_some() {
                return None;
            }
            found = Some(ptr);
        }
        let table = mem.read_u64(info).ok()?;
        let Some(symbol) = a.addr_names.get(&table.wrapping_sub(16)) else {
            continue;
        };
        if symbol.contains("__si_class_type_info") {
            pending.push((mem.read_u64(info + 16).ok()?, ptr));
        } else if symbol.contains("__vmi_class_type_info") {
            let n = mem.read_u32(info + 20).ok()?;
            if n > 128 {
                return None;
            }
            for i in 0..n as u64 {
                let base = info + 24 + i * 16;
                let flags = mem.read_u64(base + 8).ok()?;
                if flags & 2 == 0 {
                    continue;
                }
                let mut offset = ((flags as i64) >> 8) as u64;
                if flags & 1 != 0 {
                    offset = mem
                        .read_u64(mem.read_u64(ptr).ok()?.wrapping_add(offset))
                        .ok()?;
                }
                pending.push((mem.read_u64(base).ok()?, ptr.wrapping_add(offset)));
            }
        }
    }
    if seen.contains(&(source, obj)) {
        found
    } else {
        None
    }
}

pub(super) fn install(reg: &mut StubRegistry, heap: Arc<Mutex<HeapState>>) {
    reg.register(
        "__dynamic_cast",
        stub_handler(|a, mem, _| StubOutcome::Return(dynamic_cast(a, mem).unwrap_or(0))),
    );
    let add_heap = heap.clone();
    reg.register("_ZNSt3__1plIcNS_11char_traitsIcEENS_9allocatorIcEEEENS_12basic_stringIT_T0_T1_EEPKS6_RKS9_",stub_handler(move |a,mem,_|{
        // Indirect class return in x8. The result is uninitialized storage.
        let dst=a.all_regs[8];
        let mut bytes=mem.read_cstring(a.args[0],1<<20).unwrap_or_default().into_bytes();
        let Some(suffix)=read(mem,a.args[1]) else {return StubOutcome::Return(0)};
        bytes.extend(suffix);
        if mem.write_bytes(dst,&[0;24]).is_err(){return StubOutcome::Return(0)}
        let _=assign(mem,&mut add_heap.lock().unwrap(),dst,&bytes);
        StubOutcome::Return(dst)
    }));
    // libc++ hash table bucket growth. A table cannot exceed the guest heap.
    reg.register(
        "_ZNSt3__112__next_primeEm",
        stub_handler(|a, _, _| {
            let mut n = a.args[0];
            if n == 0 || n > HEAP_SIZE {
                return StubOutcome::Return(0);
            }
            if n <= 2 {
                return StubOutcome::Return(2);
            }
            n |= 1;
            loop {
                let mut d = 3;
                while d * d <= n && n % d != 0 {
                    d += 2;
                }
                if d * d > n {
                    return StubOutcome::Return(n);
                }
                n += 2;
            }
        }),
    );
    // Single guest execution thread. The first byte is the ABI completion flag.
    reg.register(
        "__cxa_guard_acquire",
        stub_handler(|a, mem, _| {
            StubOutcome::Return(mem.read_bytes(a.args[0], 1).is_ok_and(|b| b[0] == 0) as u64)
        }),
    );
    for (symbol, flag) in [("__cxa_guard_release", 1), ("__cxa_guard_abort", 0)] {
        reg.register(
            symbol,
            stub_handler(move |a, mem, _| {
                let _ = mem.write_bytes(a.args[0], &[flag]);
                StubOutcome::Return(0)
            }),
        );
    }
    for op in ["4findEcm", "5rfindEcm", "7compareEPKc", "7compareEmmPKc"] {
        let name = format!("_ZNKSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE{op}");
        reg.register(
            &name,
            stub_handler(move |a, mem, _| {
                let [obj, x, y, z, ..] = a.args;
                let data = read(mem, obj).unwrap_or_default();
                if op.contains("compare") {
                    let (slice, ptr) = if op == "7compareEPKc" {
                        (&data[..], x)
                    } else {
                        (data.get(x as usize..).unwrap_or_default(), z)
                    };
                    let slice = if op == "7compareEPKc" {
                        slice
                    } else {
                        &slice[..slice.len().min(y as usize)]
                    };
                    let other = mem.read_cstring(ptr, 1 << 20).unwrap_or_default();
                    return StubOutcome::Return(slice.cmp(other.as_bytes()) as i32 as u32 as u64);
                }
                let pos = if op == "4findEcm" {
                    data.iter()
                        .enumerate()
                        .skip(y as usize)
                        .find(|(_, b)| **b == x as u8)
                        .map(|(i, _)| i)
                } else {
                    data[..data.len().min(y.saturating_add(1) as usize)]
                        .iter()
                        .rposition(|b| *b == x as u8)
                };
                StubOutcome::Return(pos.map_or(u64::MAX, |i| i as u64))
            }),
        );
    }
    for op in [
        "aSERKS5_",
        "C2ERKS5_mmRKS4_",
        "D1Ev",
        "6assignEPKc",
        "6assignEPKcm",
        "6appendEPKc",
        "6appendEPKcm",
        "9push_backEc",
        "7replaceEmmPKcm",
        "7replaceEmmPKc",
        "6insertEmPKcm",
        "6insertEmPKc",
        "5eraseEmm",
    ] {
        let h = heap.clone();
        let symbol = format!("_ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE{op}");
        reg.register(
            &symbol,
            stub_handler(move |a, mem, _| {
                let [dst, src, n, ..] = a.args;
                let data = match op {
                    "7replaceEmmPKcm" | "7replaceEmmPKc" | "6insertEmPKcm" | "6insertEmPKc"
                    | "5eraseEmm" => read(mem, dst).and_then(|mut data| {
                        let pos = src as usize;
                        if pos > data.len() {
                            return None;
                        }
                        let insert = op.starts_with("6insert");
                        let end = if insert {
                            pos
                        } else {
                            pos.saturating_add(n as usize).min(data.len())
                        };
                        let i = if insert { 2 } else { 3 };
                        let addition = if op == "5eraseEmm" {
                            vec![]
                        } else if op.ends_with('m') {
                            let len = a.args[i + 1];
                            if len > HEAP_SIZE {
                                return None;
                            }
                            mem.read_bytes(a.args[i], len as usize).ok()?
                        } else {
                            mem.read_cstring(a.args[i], 1 << 20).ok()?.into_bytes()
                        };
                        data.splice(pos..end, addition);
                        Some(data)
                    }),
                    "C2ERKS5_mmRKS4_" => read(mem, src).and_then(|v| {
                        let suffix = v.get(n as usize..)?;
                        mem.write_bytes(dst, &[0; 24]).ok()?;
                        Some(suffix[..suffix.len().min(a.args[3] as usize)].to_vec())
                    }),
                    "D1Ev" => Some(Vec::new()),
                    "aSERKS5_" => read(mem, src),
                    "9push_backEc" => Some(vec![src as u8]),
                    _ if op.ends_with('m') && n <= HEAP_SIZE => {
                        mem.read_bytes(src, n as usize).ok()
                    }
                    _ if op.ends_with('c') => {
                        mem.read_cstring(src, 1 << 20).ok().map(String::into_bytes)
                    }
                    _ => None,
                };
                let result = data.and_then(|mut data| {
                    if op.starts_with("6append") || op == "9push_backEc" {
                        let mut prefix = read(mem, dst)?;
                        prefix.append(&mut data);
                        data = prefix;
                    }
                    assign(mem, &mut h.lock().unwrap(), dst, &data)
                });
                if result.is_none() {
                    eprintln!(
                        "[libc++] invalid string or allocation failure at {:#x}",
                        a.call_site
                    );
                    return StubOutcome::Return(0);
                }
                StubOutcome::Return(dst)
            }),
        );
    }
}

#[test]
fn short_and_long() {
    let mut mem = GuestMemory::new();
    mem.map_region(HEAP_BASE, HEAP_SIZE);
    let mut h = HeapState::new();
    for n in [22, 23, 60, 0] {
        let data = vec![42; n];
        assign(&mut mem, &mut h, HEAP_BASE, &data).unwrap();
        assert_eq!(read(&mem, HEAP_BASE).unwrap(), data);
    }
}
