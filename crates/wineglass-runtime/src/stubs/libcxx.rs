//! arm64 libc++ alternate String layout. Bytes are not required to be UTF-8.
mod nothrow;
mod sort_i32;
mod wide;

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

fn find_byte(mem: &GuestMemory, obj: u64, needle: u8, pos: u64) -> Option<u64> {
    let repr = mem.read_array::<24>(obj).ok()?;
    if repr[23] & 128 == 0 {
        let len = u64::from(repr[23]);
        if len > 22 || pos >= len {
            return None;
        }
        return repr[pos as usize..len as usize]
            .iter()
            .position(|&b| b == needle)
            .map(|offset| pos + offset as u64);
    }
    let len = u64::from_le_bytes(repr[8..16].try_into().unwrap());
    if len > HEAP_SIZE {
        return None;
    }
    let base = u64::from_le_bytes(repr[..8].try_into().unwrap());
    mem.find_byte(base, len, pos, needle).ok().flatten()
}

fn short_repr(data: &[u8]) -> Option<[u8; 24]> {
    if data.len() > 22 {
        return None;
    }
    let mut inline = [0; 24];
    inline[..data.len()].copy_from_slice(data);
    inline[23] = data.len() as u8;
    Some(inline)
}

/// Snapshot only the requested bytes before writing a potentially aliased
/// destination. Construction never owns the previous destination contents.
fn construct_substring(
    mem: &mut GuestMemory,
    heap: &Mutex<HeapState>,
    dst: u64,
    src: u64,
    pos: u64,
    count: u64,
) -> Option<()> {
    let source = mem.read_array::<24>(src).ok()?;
    if source[23] & 128 == 0 {
        let len = u64::from(source[23]);
        if len > 22 || pos > len {
            return None;
        }
        let end = pos + count.min(len - pos);
        let repr = short_repr(&source[pos as usize..end as usize])?;
        return mem.write_bytes(dst, &repr).ok();
    }
    let base = u64::from_le_bytes(source[..8].try_into().unwrap());
    let len = u64::from_le_bytes(source[8..16].try_into().unwrap());
    // Keep the original full-range check even when the slice is empty.
    if len > HEAP_SIZE || pos > len || (len != 0 && !mem.is_mapped(base, len)) {
        return None;
    }
    let take = count.min(len - pos) as usize;
    let addr = base.checked_add(pos)?;
    if take <= 22 {
        let mut repr = [0; 24];
        if take != 0 {
            if mem.fast_string_paths {
                mem.read_into(addr, &mut repr[..take]).ok()?;
            } else if len - pos >= 22 {
                let bytes = mem.read_array::<22>(addr).ok()?;
                repr[..take].copy_from_slice(&bytes[..take]);
            } else {
                let tail = mem.read_bytes(addr, take).ok()?;
                repr[..take].copy_from_slice(&tail);
            }
        }
        repr[23] = take as u8;
        return mem.write_bytes(dst, &repr).ok();
    }
    let data = mem.read_bytes(addr, take).ok()?;
    // Preserve the old constructor's empty destination on allocation failure.
    mem.write_bytes(dst, &[0; 24]).ok()?;
    assign(mem, &mut heap.lock().unwrap(), dst, &data)
}

fn assign(mem: &mut GuestMemory, heap: &mut HeapState, obj: u64, data: &[u8]) -> Option<()> {
    let old = mem.read_bytes(obj, 24).ok()?;
    let mut b = [0; 24];
    if let Some(inline) = short_repr(data) {
        b = inline;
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

// Resize changes the logical byte count, not the encoding. In particular,
// a stream can resize to NUL-fill, then write binary bytes into the result.
fn resize(
    mem: &mut GuestMemory,
    heap: &Mutex<HeapState>,
    object: u64,
    new_len: u64,
    byte: u8,
) -> Result<(), &'static str> {
    const LONG: u64 = 1 << 63;
    const CHUNK: u64 = 4096;
    if new_len >= HEAP_SIZE {
        return Err("length_error (guest C++ exceptions are not emulated)");
    }

    let mut repr: [u8; 24] = mem
        .read_bytes(object, 24)
        .map_err(|_| "invalid string object")?
        .try_into()
        .expect("string header width");
    let is_long = repr[23] & 128 != 0;
    let (ptr, len, cap) = if is_long {
        let ptr = u64::from_le_bytes(repr[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(repr[8..16].try_into().unwrap());
        let cap = u64::from_le_bytes(repr[16..24].try_into().unwrap()) & !LONG;
        if ptr == 0
            || cap > HEAP_SIZE
            || len >= cap
            || !mem.is_mapped(ptr, cap)
            || (ptr < object + 24 && object < ptr + cap)
        {
            return Err("invalid long string storage");
        }
        (ptr, len, cap)
    } else {
        let len = u64::from(repr[23]);
        if len > 22 {
            return Err("invalid short string length");
        }
        (object, len, 23)
    };
    if new_len == len {
        return Ok(());
    }
    if !is_long && new_len < cap {
        if new_len > len {
            repr[len as usize..new_len as usize].fill(byte);
        }
        repr[new_len as usize] = 0;
        repr[23] = new_len as u8;
        return mem
            .write_bytes(object, &repr)
            .map_err(|_| "invalid string object");
    }

    let write_tail = |mem: &mut GuestMemory, base| {
        let bytes = [byte; CHUNK as usize];
        let mut offset = len;
        while offset < new_len {
            let count = (new_len - offset).min(CHUNK);
            mem.write_bytes(base + offset, &bytes[..count as usize])?;
            offset += count;
        }
        mem.write_bytes(base + new_len, &[0])
    };
    if new_len < cap {
        write_tail(mem, ptr).map_err(|_| "invalid long string storage")?;
        return mem
            .write_u64(object + 8, new_len)
            .map_err(|_| "invalid string object");
    }

    // The guest heap length includes the trailing NUL. Keep the old buffer
    // intact until the new contents, terminator, and header are installed.
    let new_cap = (new_len + 16) & !15;
    let mut heap = heap.lock().unwrap();
    let new_ptr = heap.alloc(new_cap);
    if new_ptr == 0 {
        return Err("bad_alloc (guest C++ exceptions are not emulated)");
    }
    let publish = (|| {
        let mut offset = 0;
        while offset < len {
            let count = (len - offset).min(CHUNK);
            let copy = mem.read_bytes(ptr + offset, count as usize)?;
            mem.write_bytes(new_ptr + offset, &copy)?;
            offset += count;
        }
        write_tail(mem, new_ptr)?;
        repr[0..8].copy_from_slice(&new_ptr.to_le_bytes());
        repr[8..16].copy_from_slice(&new_len.to_le_bytes());
        repr[16..24].copy_from_slice(&(new_cap | LONG).to_le_bytes());
        mem.write_bytes(object, &repr)
    })();
    if publish.is_err() {
        heap.free(new_ptr);
        return Err("invalid resized string storage");
    }
    if is_long {
        heap.free(ptr);
    }
    Ok(())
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

// libc++ returns an lvalue reference. Do not copy the byte to host storage.
fn char_at(mem: &GuestMemory, object: u64, index: u64) -> Result<u64, &'static str> {
    let header = mem
        .read_bytes(object, 24)
        .map_err(|_| "invalid string object")?;
    let (base, count) = if header[23] & 128 == 0 {
        if header[23] > 22 {
            return Err("invalid short string length");
        }
        (object, u64::from(header[23]))
    } else {
        let base = u64::from_le_bytes(header[..8].try_into().expect("string header width"));
        let len = u64::from_le_bytes(header[8..16].try_into().expect("string header width"));
        if base == 0 || len > HEAP_SIZE {
            return Err("invalid long string storage");
        }
        (base, len)
    };
    if index >= count {
        return Err("out_of_range (guest C++ exceptions are not emulated)");
    }
    let addr = base.checked_add(index).ok_or("string address overflow")?;
    if !mem.is_mapped(addr, 1) {
        return Err("unmapped string byte");
    }
    Ok(addr)
}

pub(super) fn install(reg: &mut StubRegistry, heap: Arc<Mutex<HeapState>>) {
    // Narrow libc++ output streams. Store the buffer in the guest stringbuf's
    // own basic_string so its destructor follows the normal allocator path.
    reg.register(
        "_ZNSt3__18ios_base4initEPv",
        stub_handler(|a, mem, _| {
            let ios = a.args[0];
            let _ = mem.write_bytes(ios.wrapping_add(8), &[0; 136]);
            let _ = mem.write_u32(ios.wrapping_add(8), 0x1002);
            let _ = mem.write_u64(ios.wrapping_add(40), a.args[1]);
            StubOutcome::Return(ios)
        }),
    );
    for width in ["c", "w"] {
        reg.register(
            &format!("_ZNSt3__113basic_ostreamI{width}NS_11char_traitsI{width}EEE6sentryC1ERS3_"),
            stub_handler(|a, mem, _| {
                let stream = a.args[1];
                if let Ok(table) = mem.read_u64(stream) {
                    if let Ok(offset) = mem.read_u64(table.wrapping_sub(24)) {
                        let ios = stream.wrapping_add(offset);
                        let good = mem.read_u32(ios.wrapping_add(32)).ok() == Some(0);
                        if mem.read_u32(ios.wrapping_add(144)).ok() == Some(u32::MAX) {
                            let _ = mem.write_u32(ios.wrapping_add(144), 32);
                        }
                        let _ = mem.write_bytes(a.args[0], &[good as u8]);
                    }
                }
                StubOutcome::Return(a.args[0])
            }),
        );
    }
    let storage = heap.clone();
    reg.register(
        "_ZNSt3__115basic_streambufIcNS_11char_traitsIcEEE6xsputnEPKcl",
        stub_handler(move |a, mem, _| {
            let dest = a.args[0].wrapping_add(64);
            let count = a.args[2];
            if count <= 4 * 1024 * 1024 {
                if let (Some(mut data), Ok(extra)) =
                    (read(mem, dest), mem.read_bytes(a.args[1], count as usize))
                {
                    data.extend(extra);
                    if assign(mem, &mut storage.lock().unwrap(), dest, &data).is_some() {
                        return StubOutcome::Return(count);
                    }
                }
            }
            StubOutcome::Return(0)
        }),
    );
    let storage = heap.clone();
    reg.register(
        "_ZNKSt3__115basic_stringbufIcNS_11char_traitsIcEENS_9allocatorIcEEE3strEv",
        stub_handler(move |a, mem, _| {
            let dst = a.all_regs[8];
            if let Some(data) = read(mem, a.args[0].wrapping_add(64)) {
                let _ = mem.write_bytes(dst, &[0; 24]);
                let _ = assign(mem, &mut storage.lock().unwrap(), dst, &data);
            }
            StubOutcome::Return(dst)
        }),
    );
    for sym in [
        "_ZNSt3__113basic_ostreamIwNS_11char_traitsIwEEE6sentryD1Ev",
        "_ZNSt3__113basic_ostreamIcNS_11char_traitsIcEEE6sentryD1Ev",
        "_ZNSt3__113basic_ostreamIcNS_11char_traitsIcEEED2Ev",
        "_ZNSt3__115basic_streambufIcNS_11char_traitsIcEEEC2Ev",
        "_ZNSt3__115basic_streambufIcNS_11char_traitsIcEEED2Ev",
        "_ZNSt3__19basic_iosIcNS_11char_traitsIcEEED2Ev",
    ] {
        reg.register(sym, stub_handler(|a, _, _| StubOutcome::Return(a.args[0])));
    }
    wide::install(reg, &heap);
    nothrow::install(reg, &heap);
    sort_i32::install(reg);

    reg.register(
        "_ZNSt3__19to_stringEy",
        stub_handler(|a, mem, _| {
            // Darwin arm64 passes the integer in x0, with the fresh
            // nontrivial return object's storage address separately in x8.
            // Every unsigned 64-bit decimal is at most 20 bytes (SSO).
            let dst = a.all_regs[8];
            let decimal = a.args[0].to_string();
            let inline = short_repr(decimal.as_bytes()).expect("u64 decimal fits inline");
            // This is construction, not assignment: do not read/free
            // potentially uninitialized contents of the destination.
            if dst == 0 || mem.write_bytes(dst, &inline).is_err() {
                eprintln!(
                    "[compatibility] std::to_string: invalid result storage at call_site=0x{:x}",
                    a.call_site
                );
                return StubOutcome::Exit(134);
            }
            StubOutcome::Return(dst)
        }),
    );

    let resize_heap = heap.clone();
    reg.register(
        "_ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE6resizeEmc",
        stub_handler(move |a, mem, _| {
            let [object, len, byte, ..] = a.args;
            match resize(mem, &resize_heap, object, len, byte as u8) {
                Ok(()) => StubOutcome::Return(0),
                Err(message) => {
                    eprintln!(
                        "[compatibility] basic_string::resize: {message} at call_site=0x{:x}",
                        a.call_site
                    );
                    StubOutcome::Exit(134)
                }
            }
        }),
    );

    for prefix in ["_ZNSt3", "_ZNKSt3"] {
        let symbol =
            format!("{prefix}__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE2atEm");
        reg.register(
            &symbol,
            stub_handler(|a, mem, _| match char_at(mem, a.args[0], a.args[1]) {
                Ok(address) => StubOutcome::Return(address),
                Err(message) => {
                    eprintln!(
                        "[compatibility] basic_string::at: {message} at call_site=0x{:x}",
                        a.call_site
                    );
                    StubOutcome::Exit(134)
                }
            }),
        );
    }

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
    reg.register(
        "_ZNKSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE4findEcm",
        stub_handler(|a, mem, _| {
            let [obj, needle, pos, ..] = a.args;
            StubOutcome::Return(find_byte(mem, obj, needle as u8, pos).unwrap_or(u64::MAX))
        }),
    );
    for op in ["5rfindEcm", "7compareEPKc", "7compareEmmPKc"] {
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
                let pos = data[..data.len().min(y.saturating_add(1) as usize)]
                    .iter()
                    .rposition(|b| *b == x as u8);
                StubOutcome::Return(pos.map_or(u64::MAX, |i| i as u64))
            }),
        );
    }
    {
        let h = heap.clone();
        reg.register(
            "_ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEEC2ERKS5_mmRKS4_",
            stub_handler(move |a, mem, _| {
                let [dst, src, pos, count, ..] = a.args;
                if construct_substring(mem, &h, dst, src, pos, count).is_some() {
                    return StubOutcome::Return(dst);
                }
                eprintln!(
                    "[libc++] invalid string or allocation failure at {:#x}",
                    a.call_site
                );
                StubOutcome::Return(0)
            }),
        );
    }
    for op in [
        "aSERKS5_",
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

#[cfg(test)]
mod to_string_tests {
    use super::*;
    use crate::{CpuState, Machine};

    const SYMBOL: &str = "__ZNSt3__19to_stringEy";
    const OBJECT: u64 = 0x1108;
    const STUB: u64 = 0x3000;
    const ENTRY: u64 = 0x1000;

    fn call(
        reg: &mut StubRegistry,
        mem: &mut GuestMemory,
        value: u64,
        out: u64,
    ) -> Option<StubOutcome> {
        let mut regs = [0; 31];
        regs[0] = value;
        regs[8] = out;
        reg.dispatch_fp(
            SYMBOL,
            [value, 0, 0, 0, 0, 0, 0, 0],
            [0; 8],
            0,
            STUB,
            0,
            regs,
            mem,
        )
    }

    #[test]
    fn zero_and_unsigned_max_build_exact_nul_terminated_inline_objects() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        for (value, expected) in [(0, b"0".as_slice()), (u64::MAX, b"18446744073709551615")] {
            mem.write_bytes(OBJECT - 1, &[0xff; 26]).unwrap();
            assert!(matches!(
                call(&mut reg, &mut mem, value, OBJECT),
                Some(StubOutcome::Return(_))
            ));
            let repr = mem.read_array::<24>(OBJECT).unwrap();
            assert_eq!(repr[23] as usize, expected.len());
            assert_eq!(&repr[..expected.len()], expected);
            assert_eq!(repr[expected.len()], 0);
            assert_eq!(mem.read_array::<1>(OBJECT - 1).unwrap(), [0xff]);
            assert_eq!(mem.read_array::<1>(OBJECT + 24).unwrap(), [0xff]);
        }
    }

    #[test]
    fn imported_arm64_call_uses_x8_and_never_frees_old_contents() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_u32(ENTRY, 0xaa01_03e8).unwrap(); // mov x8, x1
        mem.write_u32(ENTRY + 4, 0xd61f_0040).unwrap(); // br x2
        let allocation = match reg.dispatch("malloc", [32, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem)
        {
            Some(StubOutcome::Return(p)) if p >= HEAP_BASE => p,
            other => panic!("guest malloc failed: {other:?}"),
        };
        // Raw storage looks like a live long record, but it does not own it:
        // construction cannot read or destroy these bytes as an existing object.
        mem.write_u64(OBJECT, allocation).unwrap();
        mem.write_u64(OBJECT + 8, 24).unwrap();
        mem.write_u64(OBJECT + 16, (1 << 63) | 32).unwrap();
        let imports = vec![ResolvedImport {
            name: SYMBOL.into(),
            library: None,
            stub_addr: STUB,
            known: true,
        }];
        let mut m = Machine::new(CpuState::new(ENTRY, 0x1f00), mem, reg, imports);
        assert!(m
            .call_guest_callback(ENTRY, &[1 << 63, OBJECT, STUB], &[], 32)
            .is_ok());
        assert_eq!(&read(&m.memory, OBJECT).unwrap(), b"9223372036854775808");
        let next = m
            .stubs
            .dispatch("malloc", [32, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut m.memory);
        assert!(matches!(next, Some(StubOutcome::Return(p)) if p >= HEAP_BASE && p != allocation));
    }

    #[test]
    fn invalid_hidden_storage_does_not_partially_construct() {
        let mut reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_bytes(0x1ff0, &[0xaa; 16]).unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, 7, 0x1ff0),
            Some(StubOutcome::Exit(134))
        );
        assert_eq!(mem.read_array::<16>(0x1ff0).unwrap(), [0xaa; 16]);
    }
}

#[cfg(test)]
mod resize_tests {
    use super::*;

    const RESIZE: &str =
        "__ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEE6resizeEmc";
    const OBJECT: u64 = 0x1000;

    fn fixture() -> (StubRegistry, GuestMemory) {
        let reg = StubRegistry::with_builtins();
        let mut mem = GuestMemory::new();
        mem.map_region(OBJECT, 24);
        mem.map_region(HEAP_BASE, HEAP_SIZE);
        mem.write_bytes(OBJECT, &[0x61, 0, 0xff]).unwrap();
        mem.write_bytes(OBJECT + 23, &[3]).unwrap();
        (reg, mem)
    }

    fn call(
        reg: &mut StubRegistry,
        mem: &mut GuestMemory,
        len: u64,
        fill: u64,
    ) -> Option<StubOutcome> {
        reg.dispatch(RESIZE, [OBJECT, len, fill, 0, 0, 0, 0, 0], 0, 0, 0, mem)
    }

    #[test]
    fn short_growth_preserves_nul_and_non_utf8_then_appends_the_fill_byte() {
        let (mut reg, mut mem) = fixture();
        assert_eq!(
            call(&mut reg, &mut mem, 6, 0x1ba),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(
            mem.read_bytes(OBJECT, 7).unwrap(),
            [0x61, 0, 0xff, 0xba, 0xba, 0xba, 0]
        );
        assert_eq!(mem.read_bytes(OBJECT + 23, 1).unwrap(), [6]);
    }

    #[test]
    fn growth_across_the_inline_boundary_and_shrink_preserve_the_logical_bytes() {
        let (mut reg, mut mem) = fixture();
        assert_eq!(
            call(&mut reg, &mut mem, 25, 0x42),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(mem.read_u64(OBJECT + 8).unwrap(), 25);
        assert!(mem.read_u64(OBJECT + 16).unwrap() >= (1 << 63) + 26);
        let data = mem.read_u64(OBJECT).unwrap();
        assert!(data >= HEAP_BASE && mem.is_mapped(data, 26));
        let mut expected = vec![0x61, 0, 0xff];
        expected.extend([0x42; 22]);
        expected.push(0);
        assert_eq!(mem.read_bytes(data, 26).unwrap(), expected);

        assert_eq!(
            call(&mut reg, &mut mem, 2, 0xfe),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(mem.read_u64(OBJECT).unwrap(), data);
        assert_eq!(mem.read_u64(OBJECT + 8).unwrap(), 2);
        assert_eq!(mem.read_bytes(data, 3).unwrap(), [0x61, 0, 0]);

        assert_eq!(call(&mut reg, &mut mem, 8, 0), Some(StubOutcome::Return(0)));
        assert_eq!(mem.read_u64(OBJECT).unwrap(), data);
        assert_eq!(mem.read_u64(OBJECT + 8).unwrap(), 8);
        assert_eq!(
            mem.read_bytes(data, 9).unwrap(),
            [0x61, 0, 0, 0, 0, 0, 0, 0, 0]
        );

        assert_eq!(
            call(&mut reg, &mut mem, 7003, 0xd3),
            Some(StubOutcome::Return(0))
        );
        let replacement = mem.read_u64(OBJECT).unwrap();
        assert_ne!(replacement, data);
        assert_eq!(mem.read_u64(OBJECT + 8).unwrap(), 7003);
        assert_eq!(
            mem.read_bytes(replacement, 10).unwrap(),
            [0x61, 0, 0, 0, 0, 0, 0, 0, 0xd3, 0xd3]
        );
        assert_eq!(
            mem.read_bytes(replacement + 7001, 3).unwrap(),
            [0xd3, 0xd3, 0]
        );
        assert_eq!(
            reg.dispatch("malloc", [26, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem),
            Some(StubOutcome::Return(data))
        );
    }

    #[test]
    fn oversized_resize_does_not_change_the_original_string() {
        let (mut reg, mut mem) = fixture();
        let before = mem.read_bytes(OBJECT, 24).unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, u64::MAX, 0),
            Some(StubOutcome::Exit(134))
        );
        assert_eq!(mem.read_bytes(OBJECT, 24).unwrap(), before);
    }
}

#[cfg(test)]
mod substring_tests {
    use super::*;
    const SRC: u64 = 0x1000;
    const DST: u64 = 0x1080;
    fn fixture() -> (GuestMemory, Mutex<HeapState>) {
        let mut mem = GuestMemory::new();
        mem.map_region(SRC, 0x1000);
        mem.map_region(HEAP_BASE, HEAP_SIZE);
        (mem, Mutex::new(HeapState::new()))
    }

    #[test]
    fn substring_copies_requested_bytes_and_preserves_binary_data() {
        let (mut mem, heap) = fixture();
        let data: Vec<u8> = (0..9000).map(|i| i as u8).collect();
        assign(&mut mem, &mut heap.lock().unwrap(), SRC, &data).unwrap();
        let source = mem.read_u64(SRC).unwrap();
        let mut registry = StubRegistry::with_builtins();
        const SYMBOL: &str =
            "__ZNSt3__112basic_stringIcNS_11char_traitsIcEENS_9allocatorIcEEEC2ERKS5_mmRKS4_";
        let call = |r: &mut StubRegistry, m: &mut GuestMemory, p, n| {
            r.dispatch(SYMBOL, [DST, SRC, p, n, 0, 0, 0, 0], 0, 0, 0, m)
        };
        assert_eq!(
            call(&mut registry, &mut mem, 4090, 22),
            Some(StubOutcome::Return(DST))
        );
        assert_eq!(read(&mem, DST).unwrap(), &data[4090..4112]);
        // Use the fixture's shared heap for allocating another long string.
        assert_eq!(
            construct_substring(&mut mem, &heap, DST, SRC, 8975, u64::MAX),
            Some(())
        );
        assert_eq!(read(&mem, DST).unwrap(), &data[8975..]);
        let result = mem.read_u64(DST).unwrap();
        assert_ne!(source, result);
        assert_eq!(mem.read_u8(result + 25).unwrap(), 0);
        assert_eq!(read(&mem, SRC).unwrap(), data);
        assert_eq!(
            call(&mut registry, &mut mem, 9001, 0),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(mem.read_u64(DST).unwrap(), result);
        heap.lock().unwrap().free(result);
        assert_eq!(
            call(&mut registry, &mut mem, 9000, u64::MAX),
            Some(StubOutcome::Return(DST))
        );
        assert_eq!(mem.read_array::<24>(DST).unwrap(), [0; 24]);
    }

    #[test]
    fn substring_alias_and_invalid_ranges_preserve_original_behavior() {
        let (mut mem, heap) = fixture();
        let data = [b'A', 0, 0xff, b'Z'];
        mem.write_bytes(SRC, &short_repr(&data).unwrap()).unwrap();
        assert_eq!(
            construct_substring(&mut mem, &heap, SRC + 2, SRC, 1, 3),
            Some(())
        );
        assert_eq!(read(&mem, SRC + 2).unwrap(), &data[1..]);

        mem.write_bytes(SRC, &[0; 24]).unwrap();
        mem.write_u64(SRC, 0x1ffc).unwrap();
        mem.write_u64(SRC + 8, 24).unwrap();
        mem.write_u64(SRC + 16, (1 << 63) | 32).unwrap();
        mem.write_bytes(DST, &[0x55; 24]).unwrap();
        assert_eq!(construct_substring(&mut mem, &heap, DST, SRC, 0, 1), None);
        assert_eq!(construct_substring(&mut mem, &heap, DST, SRC, 24, 0), None);
        assert_eq!(mem.read_array::<24>(DST).unwrap(), [0x55; 24]);
    }

    #[test]
    fn short_result_from_long_string_preserves_binary_tail_sparse_bytes_and_aliases() {
        for tail in 0..=23_u64 {
            for count in [0, 1, 4, 12, 22, u64::MAX] {
                for dst_case in 0..3 {
                    let cases = [false, true].map(|fast| {
                        let (mut mem, heap) = fixture();
                        mem.fast_string_paths = fast;
                        let addr = 0x4000;
                        mem.map_region(addr, 0x1010);
                        let raw = [0xff, 0x00, 0xd3, 0x0d].repeat(8);
                        let base = addr + 0xfe8;
                        mem.write_u64(SRC, base).unwrap();
                        mem.write_u64(SRC + 8, 40).unwrap();
                        mem.write_u64(SRC + 16, (1 << 63) | 64).unwrap();
                        mem.write_bytes(base, &raw).unwrap();
                        let dst = [DST, SRC, base + 4][dst_case];
                        let result =
                            construct_substring(&mut mem, &heap, dst, SRC, 40 - tail, count);
                        (
                            result,
                            mem.read_bytes(dst, 24).ok(),
                            mem.read_bytes(base, 40).ok(),
                        )
                    });
                    assert_eq!(
                        cases[0], cases[1],
                        "tail={tail} count={count} dst={dst_case}"
                    );
                }
            }
        }
    }
}
