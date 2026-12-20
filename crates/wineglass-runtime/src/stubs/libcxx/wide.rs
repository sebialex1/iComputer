use super::*;

const LIMIT: usize = 1 << 20;
fn wide(mem: &GuestMemory, p: u64, n: Option<usize>) -> Option<Vec<u32>> {
    let len = n.unwrap_or(LIMIT);
    if len > LIMIT {
        return None;
    }
    let mut v = Vec::new();
    for i in 0..len {
        let c = mem.read_u32(p.checked_add(i as u64 * 4)?).ok()?;
        if c == 0 && n.is_none() {
            return Some(v);
        }
        v.push(c);
    }
    n.map(|_| v)
}
fn get(mem: &GuestMemory, obj: u64) -> Option<Vec<u32>> {
    let b = mem.read_array::<24>(obj).ok()?;
    if b[23] & 128 == 0 {
        if b[23] > 4 {
            return None;
        }
        wide(mem, obj, Some(b[23] as usize))
    } else {
        wide(
            mem,
            mem.read_u64(obj).ok()?,
            Some(mem.read_u64(obj + 8).ok()? as usize),
        )
    }
}
fn put(mem: &mut GuestMemory, heap: &mut HeapState, obj: u64, v: &[u32], cap: usize) -> Option<()> {
    if cap > LIMIT || v.len() > cap {
        return None;
    }
    let old = mem.read_array::<24>(obj).ok()?;
    let mut data = [0u8; 24];
    if cap <= 4 {
        for (c, slot) in v.iter().zip(data.chunks_exact_mut(4)) {
            slot.copy_from_slice(&c.to_le_bytes());
        }
        data[23] = v.len() as u8;
    } else {
        let size = (cap + 1).next_multiple_of(4);
        let p = heap.alloc(size as u64 * 4);
        if p == 0 {
            return None;
        }
        let mut bytes = Vec::with_capacity(size * 4);
        for c in v {
            bytes.extend(c.to_le_bytes());
        }
        bytes.extend([0; 4]);
        mem.write_bytes(p, &bytes).ok()?;
        data[..8].copy_from_slice(&p.to_le_bytes());
        data[8..16].copy_from_slice(&(v.len() as u64).to_le_bytes());
        data[16..].copy_from_slice(&((size as u64) | (1 << 63)).to_le_bytes());
    }
    mem.write_bytes(obj, &data).ok()?;
    if old[23] & 128 != 0 {
        heap.free(u64::from_le_bytes(old[..8].try_into().ok()?));
    }
    Some(())
}
fn convert(mem: &mut GuestMemory, a: [u64; 8], input: bool) -> Option<u64> {
    let [_, _, mut src, end, consumed, mut dst, limit, written] = a;
    if end.checked_sub(src)? > 4 * LIMIT as u64 || limit < dst {
        return None;
    }
    let mut result = 0;
    while src < end {
        let mut buf = [0u8; 4];
        let (advance, n) = if input {
            let b = mem.read_bytes(src, (end - src).min(4) as usize).ok()?;
            let n = match b[0] {
                0..=127 => 1,
                194..=223 => 2,
                224..=239 => 3,
                240..=244 => 4,
                _ => {
                    result = 2;
                    break;
                }
            };
            if n > b.len() {
                result = 1;
                break;
            }
            let Ok(s) = std::str::from_utf8(&b[..n]) else {
                result = 2;
                break;
            };
            buf = (s.chars().next()? as u32).to_le_bytes();
            (n as u64, 4)
        } else {
            if end - src < 4 {
                result = 1;
                break;
            }
            let Some(ch) = char::from_u32(mem.read_u32(src).ok()?) else {
                result = 2;
                break;
            };
            (4, ch.encode_utf8(&mut buf).len())
        };
        if limit - dst < n as u64 {
            result = 1;
            break;
        }
        mem.write_bytes(dst, &buf[..n]).ok()?;
        dst += n as u64;
        src += advance;
    }
    mem.write_u64(consumed, src).ok()?;
    mem.write_u64(written, dst).ok()?;
    Some(result)
}
pub(super) fn install(reg: &mut StubRegistry, heap: &Arc<Mutex<HeapState>>) {
    reg.register(
        "wmemchr",
        stub_handler(|a, mem, _| {
            let [base, needle, count, ..] = a.args;
            for i in 0..count.min(u64::MAX / 4) {
                let Some(addr) = base.checked_add(4 * i) else {
                    break;
                };
                let Ok(c) = mem.read_u32(addr) else { break };
                if c == needle as u32 {
                    return StubOutcome::Return(addr);
                }
            }
            StubOutcome::Return(0)
        }),
    );
    reg.register(
        "wmemcmp",
        stub_handler(|a, mem, _| {
            let [mut left, mut right, count, ..] = a.args;
            for _ in 0..count {
                let (Ok(x), Ok(y)) = (mem.read_u32(left), mem.read_u32(right)) else {
                    break;
                };
                if x != y {
                    return StubOutcome::Return(if (x as i32) < (y as i32) { u64::MAX } else { 1 });
                }
                left = left.wrapping_add(4);
                right = right.wrapping_add(4);
            }
            StubOutcome::Return(0)
        }),
    );
    let storage = heap.clone();
    reg.register(
        "_ZNSt3__115basic_streambufIwNS_11char_traitsIwEEE6xsputnEPKwl",
        stub_handler(move |a, mem, _| {
            let [buf, src, count, ..] = a.args;
            let mut write = || -> Option<()> {
                let obj = buf.checked_add(64)?;
                let mut v = get(mem, obj)?;
                let input = wide(mem, src, Some(count as usize))?;
                let cur = mem.read_u64(buf + 48).ok()?;
                let start = mem.read_u64(buf + 40).ok()?;
                let pos = usize::try_from(cur.checked_sub(start)? / 4).ok()?;
                let end = pos.checked_add(input.len())?;
                if pos > v.len() || end > LIMIT {
                    return None;
                }
                v.resize(end.max(v.len()), 0);
                v[pos..end].copy_from_slice(&input);
                put(mem, &mut storage.lock().unwrap(), obj, &v, v.len())?;
                let base = if v.len() > 4 {
                    mem.read_u64(obj).ok()?
                } else {
                    obj
                };
                let limit = base + 4 * v.len() as u64;
                mem.write_u64(buf + 40, base).ok()?;
                mem.write_u64(buf + 48, base + 4 * end as u64).ok()?;
                mem.write_u64(buf + 56, limit).ok()?;
                mem.write_u64(buf + 88, limit).ok()?;
                Some(())
            };

            StubOutcome::Return(if write().is_some() { count } else { 0 })
        }),
    );
    // C-locale narrow and wide ctype facets use the ASCII widening operation.
    let mut facet = None;
    reg.register(
        "_ZNKSt3__16locale9use_facetERNS0_2idE",
        stub_handler(move |_, mem, _| {
            if facet.is_none() {
                if let Some(base) = mem.allocate_scratch(160) {
                    let _ = mem.write_u64(base, base + 16);
                    for slot in [0x38, 0x58] {
                        let _ = mem.write_u64(base + 16 + slot, base + 144);
                    }
                    let _ = mem.write_u32(base + 144, 0x53001c20); // uxtb w0,w1
                    let _ = mem.write_u32(base + 148, 0xd65f03c0); // ret
                    facet = Some(base);
                }
            }
            StubOutcome::Return(facet.unwrap_or(0))
        }),
    );
    reg.register(
        "_ZNKSt3__18ios_base6getlocEv",
        stub_handler(|a, mem, _| {
            let _ = mem.write_u64(a.all_regs[8], 0);
            StubOutcome::Return(a.all_regs[8])
        }),
    );
    reg.register(
        "_ZNSt3__18ios_base5clearEj",
        stub_handler(|a, mem, _| {
            let _ = mem.write_u32(a.args[0].wrapping_add(32), a.args[1] as u32);
            StubOutcome::Return(0)
        }),
    );
    for width in ["c", "w"] {
        reg.register(
            &format!("_ZNSt3__113basic_istreamI{width}NS_11char_traitsI{width}EEE6sentryC1ERS3_b"),
            stub_handler(|a, mem, _| {
                let stream = a.args[1];
                // After a final unterminated line only eofbit is set. The next
                // attempted extraction must also set failbit, ending getline loops.
                let state = mem
                    .read_u64(stream)
                    .ok()
                    .and_then(|v| mem.read_u64(v.wrapping_sub(24)).ok())
                    .map(|off| stream.wrapping_add(off).wrapping_add(32));
                let mut good = false;
                if let Some(address) = state {
                    if let Ok(bits) = mem.read_u32(address) {
                        good = bits == 0;
                        if !good {
                            let _ = mem.write_u32(address, bits | 4);
                        }
                    }
                }
                let _ = mem.write_bytes(a.args[0], &[good as u8]);
                StubOutcome::Return(a.args[0])
            }),
        );
        reg.register(
            &format!("_ZNSt3__115basic_streambufI{width}NS_11char_traitsI{width}EEE5uflowEv"),
            stub_handler(move |a, mem, _| {
                let buf = a.args[0];
                let cur = mem.read_u64(buf.wrapping_add(24)).unwrap_or(0);
                let end = mem.read_u64(buf.wrapping_add(32)).unwrap_or(0);
                let size = if width == "w" { 4 } else { 1 };
                if cur == 0 || end.saturating_sub(cur) < size {
                    return StubOutcome::Return(u32::MAX as u64);
                }
                let v = mem
                    .read_scalar(cur, size as usize)
                    .unwrap_or(u32::MAX as u64);
                let _ = mem.write_u64(buf.wrapping_add(24), cur + size);
                StubOutcome::Return(v)
            }),
        );
    }
    reg.register(
        "_ZNSt3__115basic_streambufIwNS_11char_traitsIwEEEC2Ev",
        stub_handler(|a, mem, _| {
            let _ = mem.write_bytes(a.args[0], &[0; 64]);
            StubOutcome::Return(a.args[0])
        }),
    );
    for name in [
        "_ZNSt3__17codecvtIwc11__mbstate_tEC2Em",
        "_ZNSt3__17codecvtIwc11__mbstate_tED2Ev",
    ] {
        reg.register(name, stub_handler(|a, _, _| StubOutcome::Return(a.args[0])));
    }
    for (op, val) in [
        ("11do_encodingEv", 0),
        ("13do_max_lengthEv", 4),
        ("16do_always_noconvEv", 0),
        ("10do_unshiftER11__mbstate_tPcS4_RS4_", 3),
    ] {
        reg.register(
            &format!("_ZNKSt3__114__codecvt_utf8IwE{op}"),
            stub_handler(move |_, _, _| StubOutcome::Return(val)),
        );
    }
    for (op, input) in [
        ("5do_inER11__mbstate_tPKcS5_RS5_PwS7_RS7_", true),
        ("6do_outER11__mbstate_tPKwS5_RS5_PcS7_RS7_", false),
    ] {
        reg.register(
            &format!("_ZNKSt3__114__codecvt_utf8IwE{op}"),
            stub_handler(move |a, mem, _| {
                StubOutcome::Return(convert(mem, a.args, input).unwrap_or(2))
            }),
        );
    }
    reg.register(
        "wcslen",
        stub_handler(|a, mem, _| {
            StubOutcome::Return(wide(mem, a.args[0], None).map_or(0, |v| v.len() as u64))
        }),
    );
    reg.register(
        "_ZNKSt3__112basic_stringIwNS_11char_traitsIwEENS_9allocatorIwEEE4findEwm",
        stub_handler(|a, mem, _| {
            let [obj, ch, start, ..] = a.args;
            StubOutcome::Return(
                get(mem, obj)
                    .and_then(|v| {
                        v.iter()
                            .enumerate()
                            .skip(start as usize)
                            .find(|(_, c)| **c == ch as u32)
                            .map(|(i, _)| i as u64)
                    })
                    .unwrap_or(u64::MAX),
            )
        }),
    );
    for op in [
        "6appendEPKwm",
        "6assignEPKw",
        "6resizeEmw",
        "7replaceEmmPKwm",
        "9push_backEw",
        "aSERKS5_",
        "C2ERKS5_mmRKS4_",
        "9__grow_byEmmmmmm",
    ] {
        let heap = heap.clone();
        reg.register(
            &format!("_ZNSt3__112basic_stringIwNS_11char_traitsIwEENS_9allocatorIwEEE{op}"),
            stub_handler(move |a, mem, _| {
                let [obj, x, y, z, n, ..] = a.args;
                let mut run = || -> Option<()> {
                    if op.starts_with("C2") {
                        mem.write_bytes(obj, &[0; 24]).ok()?;
                    }
                    let mut v = get(mem, obj)?;
                    let mut cap = 0;
                    match op {
                        "6appendEPKwm" => v.extend(wide(mem, x, Some(y as usize))?),
                        "6assignEPKw" => v = wide(mem, x, None)?,
                        "6resizeEmw" if x <= LIMIT as u64 => v.resize(x as usize, y as u32),
                        "9push_backEw" => v.push(x as u32),
                        "aSERKS5_" => v = get(mem, x)?,
                        "C2ERKS5_mmRKS4_" => {
                            v = get(mem, x)?
                                .into_iter()
                                .skip(y as usize)
                                .take(z as usize)
                                .collect()
                        }
                        "7replaceEmmPKwm" if x <= v.len() as u64 => {
                            v.splice(
                                x as usize..v.len().min(x.saturating_add(y) as usize),
                                wide(mem, z, Some(n as usize))?,
                            );
                        }
                        "9__grow_byEmmmmmm" => cap = x.checked_add(y)? as usize,
                        _ => return None,
                    }
                    put(mem, &mut heap.lock().unwrap(), obj, &v, cap.max(v.len()))
                };
                StubOutcome::Return(if (run)().is_some() { obj } else { 0 })
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unicode_roundtrip_and_partial_conversion() {
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        let sample = "Aé🌍".as_bytes();
        mem.write_bytes(0x1000, sample).unwrap();
        let mut args = [0, 0, 0x1000, 0x1007, 0x1100, 0x1200, 0x1208, 0x1108];
        assert_eq!(convert(&mut mem, args, true), Some(1));
        assert_eq!(mem.read_u64(0x1100).unwrap(), 0x1003);
        args[6] += 4;
        assert_eq!(convert(&mut mem, args, true), Some(0));
        assert_eq!(mem.read_u32(0x1208).unwrap(), 0x1f30d);
        assert_eq!(
            convert(
                &mut mem,
                [0, 0, 0x1200, 0x120c, 0x1100, 0x1300, 0x1320, 0x1108],
                false
            ),
            Some(0)
        );
        assert_eq!(mem.read_bytes(0x1300, 7).unwrap(), sample);
    }

    #[test]
    fn wide_strings_switch_between_inline_and_heap() {
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.map_region(HEAP_BASE, HEAP_SIZE);
        let mut heap = HeapState::new();
        for n in [3, 4, 5, 120, 0] {
            let v = vec![0x1f30d; n];
            put(&mut mem, &mut heap, 0x1100, &v, n).unwrap();
            assert_eq!(get(&mem, 0x1100).unwrap(), v);
        }
    }
}
