mod code_cache;
#[cfg(test)]
mod mapping_perf;

use std::collections::HashMap;
use std::fmt;

pub const PAGE_SIZE: u64 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryError {
    Unmapped { addr: u64, len: u64 },
    Overflow { addr: u64 },
}
impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unmapped { addr, len } => write!(
                f,
                "unmapped guest memory read/write at 0x{addr:x} len {len}"
            ),
            Self::Overflow { addr } => write!(f, "guest address overflow at 0x{addr:x}"),
        }
    }
}
impl std::error::Error for MemoryError {}
pub type MemResult<T> = Result<T, MemoryError>;

/// Sparse, bounds-checked guest memory. Pages are allocated on demand;
/// accessing an address outside any mapped region is an error, never UB.
#[derive(Debug, Default)]
pub struct GuestMemory {
    pub(crate) reservation: Option<(u64, usize)>,
    code: code_cache::CodeCache,
    #[cfg(test)]
    code_cache_fills: u64,
    pages: HashMap<u64, Box<[u8; 4096]>>,
    mapped: Vec<(u64, u64)>, // [start, end)
    scratch: HashMap<u64, u64>,
}

impl GuestMemory {
    pub fn new() -> Self {
        Self::default()
    }
    #[cfg(test)]
    pub(crate) fn code_cache_fill_count(&self) -> u64 {
        self.code_cache_fills
    }

    pub fn map_region(&mut self, start: u64, size: u64) {
        if size == 0 {
            return;
        }
        let end = start.saturating_add(size);
        self.mapped.push((start, end));
        self.mapped.sort();
    }
    /// Allocate sparse, temporary guest storage disjoint from ordinary mappings.
    pub fn allocate_scratch(&mut self, len: u64) -> Option<u64> {
        const START: u64 = 0x6000_0000;
        const END: u64 = 0x6800_0000;
        let round = |value: u64| {
            value
                .checked_add(PAGE_SIZE - 1)
                .map(|v| v & !(PAGE_SIZE - 1))
        };
        let size = round(len.max(1))?;
        let mut start = START;
        for &(lo, hi) in &self.mapped {
            if hi <= start {
                continue;
            }
            if start.checked_add(size)? <= lo {
                break;
            }
            start = round(hi)?;
        }
        let end = start.checked_add(size)?;
        if end > END {
            return None;
        }
        self.map_region(start, size);
        self.scratch.insert(start, end);
        Some(start)
    }

    pub(crate) fn is_scratch_base(&self, base: u64) -> bool {
        self.scratch.contains_key(&base)
    }

    /// Revoke only storage allocated by allocate_scratch.
    pub fn release_scratch(&mut self, start: u64) {
        let Some(end) = self.scratch.remove(&start) else {
            return;
        };
        let idx = self
            .mapped
            .binary_search(&(start, end))
            .expect("live scratch region");
        self.mapped.remove(idx);
        for page in (start..end).step_by(PAGE_SIZE as usize) {
            self.pages.remove(&page);
            self.code.invalidate(page / PAGE_SIZE);
        }
        if self
            .reservation
            .is_some_and(|(a, n)| a < end && a.saturating_add(n as u64) > start)
        {
            self.reservation = None;
        }
    }

    pub fn is_mapped(&self, addr: u64, len: u64) -> bool {
        let end = match addr.checked_add(len) {
            Some(e) => e,
            None => return false,
        };
        self.mapped.iter().any(|(s, e)| addr >= *s && end <= *e)
    }
    fn page_mut(&mut self, addr: u64) -> &mut Box<[u8; 4096]> {
        self.pages
            .entry(addr & !(PAGE_SIZE - 1))
            .or_insert_with(|| Box::new([0u8; 4096]))
    }
    pub fn write_bytes(&mut self, mut addr: u64, mut data: &[u8]) -> MemResult<()> {
        if !data.is_empty() && !self.is_mapped(addr, data.len() as u64) {
            return Err(MemoryError::Unmapped {
                addr,
                len: data.len() as u64,
            });
        }
        if let Some((base, len)) = self.reservation {
            if addr < base + len as u64 && base < addr + data.len() as u64 {
                self.reservation = None;
            }
        }
        while !data.is_empty() {
            self.code.invalidate(addr / PAGE_SIZE);
            let page = addr & !(PAGE_SIZE - 1);
            let off = (addr - page) as usize;
            let n = (4096 - off).min(data.len());
            let p = self.page_mut(addr);
            p[off..off + n].copy_from_slice(&data[..n]);
            addr += n as u64;
            data = &data[n..];
        }
        Ok(())
    }
    pub fn read_bytes(&self, addr: u64, len: usize) -> MemResult<Vec<u8>> {
        if len > 0 && !self.is_mapped(addr, len as u64) {
            return Err(MemoryError::Unmapped {
                addr,
                len: len as u64,
            });
        }
        let mut out = Vec::with_capacity(len);
        let mut cur = addr;
        let mut remain = len;
        while remain > 0 {
            let page = cur & !(PAGE_SIZE - 1);
            let off = (cur - page) as usize;
            let n = (4096 - off).min(remain);
            match self.pages.get(&page) {
                Some(p) => out.extend_from_slice(&p[off..off + n]),
                None => out.extend(std::iter::repeat(0u8).take(n)),
            }
            cur += n as u64;
            remain -= n;
        }
        Ok(out)
    }
    /// Search a validated guest byte range without copying it. Unallocated
    /// pages inside a mapped range read as zero, just like `read_bytes`.
    pub(crate) fn find_byte(
        &self,
        addr: u64,
        len: u64,
        from: u64,
        needle: u8,
    ) -> MemResult<Option<u64>> {
        if len != 0 && !self.is_mapped(addr, len) {
            return Err(MemoryError::Unmapped { addr, len });
        }
        let mut index = from;
        while index < len {
            let at = addr + index;
            let base = at & !(PAGE_SIZE - 1);
            let offset = at - base;
            let count = (len - index).min(PAGE_SIZE - offset);
            match self.pages.get(&base) {
                Some(page) => {
                    let bytes = &page[offset as usize..(offset + count) as usize];
                    if let Some(i) = bytes.iter().position(|&b| b == needle) {
                        return Ok(Some(index + i as u64));
                    }
                }
                None if needle == 0 => return Ok(Some(index)),
                None => {}
            }
            index += count;
        }
        Ok(None)
    }
    #[inline]
    pub fn instruction(&mut self, pc: u64) -> MemResult<u32> {
        if pc & 3 != 0 {
            return self.read_u32(pc);
        }
        let tag = pc / PAGE_SIZE;
        let index = ((pc % PAGE_SIZE) / 4) as usize;
        if let Some(word) = self.code.get(tag, index) {
            return Ok(word);
        }
        let base = tag * PAGE_SIZE;
        if !self.is_mapped(base, PAGE_SIZE) {
            return self.read_u32(pc);
        }
        let Some(page) = self.pages.get(&base) else {
            return Ok(0);
        };
        #[cfg(test)]
        {
            self.code_cache_fills += 1;
        }
        Ok(self.code.fill(tag, index, page))
    }

    pub(crate) fn read_array<const N: usize>(&self, addr: u64) -> MemResult<[u8; N]> {
        let offset = addr as usize & 4095;
        if !self.is_mapped(addr, N as u64) {
            return Err(MemoryError::Unmapped {
                addr,
                len: N as u64,
            });
        }
        let mut bytes = [0; N];
        if offset + N <= 4096 {
            if let Some(page) = self.pages.get(&(addr & !4095)) {
                bytes.copy_from_slice(&page[offset..offset + N]);
            }
        } else {
            // Validate the entire operand above, then copy mapped portions
            // in order. Never allocate a host Vec for a scalar/SIMD access.
            let mut cursor = addr;
            let mut rest = bytes.as_mut_slice();
            while !rest.is_empty() {
                let offset = cursor as usize & 4095;
                let len = rest.len().min(4096 - offset);
                if let Some(page) = self.pages.get(&(cursor & !4095)) {
                    rest[..len].copy_from_slice(&page[offset..offset + len]);
                }
                rest = &mut rest[len..];
                cursor += len as u64;
            }
        }
        Ok(bytes)
    }
    pub fn read_u8(&self, addr: u64) -> MemResult<u8> {
        Ok(self.read_array::<1>(addr)?[0])
    }
    pub fn read_u32(&self, addr: u64) -> MemResult<u32> {
        Ok(u32::from_le_bytes(self.read_array(addr)?))
    }
    pub fn read_u64(&self, addr: u64) -> MemResult<u64> {
        Ok(u64::from_le_bytes(self.read_array(addr)?))
    }
    pub(crate) fn read_u128(&self, addr: u64) -> MemResult<u128> {
        Ok(u128::from_le_bytes(self.read_array(addr)?))
    }
    #[inline]
    pub(crate) fn read_scalar(&self, addr: u64, width: usize) -> MemResult<u64> {
        match width {
            1 => self.read_u8(addr).map(u64::from),
            2 => Ok(u64::from(u16::from_le_bytes(self.read_array(addr)?))),
            4 => self.read_u32(addr).map(u64::from),
            8 => self.read_u64(addr),
            _ => unreachable!("only fixed register operand widths are supported"),
        }
    }
    pub fn write_u32(&mut self, addr: u64, v: u32) -> MemResult<()> {
        self.write_bytes(addr, &v.to_le_bytes())
    }
    pub fn write_u64(&mut self, addr: u64, v: u64) -> MemResult<()> {
        self.write_bytes(addr, &v.to_le_bytes())
    }
    /// Read a NUL-terminated string, capped to avoid runaway scans.
    pub fn read_cstring(&self, addr: u64, max: usize) -> MemResult<String> {
        let mut out = Vec::new();
        let mut cur = addr;
        loop {
            if out.len() >= max {
                break;
            }
            let [b] = self.read_array::<1>(cur)?;
            if b == 0 {
                break;
            }
            out.push(b);
            cur += 1;
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }
}

#[test]
fn code_cache_tracks_writes_and_aliases() {
    let mut m = GuestMemory::new();
    m.map_region(0x1000, 0x22000);
    m.write_u32(0x1000, 1).unwrap();
    assert_eq!(m.instruction(0x1000).unwrap(), 1);
    m.write_u32(0x1000, 2).unwrap();
    assert_eq!(m.instruction(0x1000).unwrap(), 2);
    m.write_u32(0x21000, 3).unwrap();
    assert_eq!(m.instruction(0x21000).unwrap(), 3);
    assert_eq!(m.instruction(0x1000).unwrap(), 2);
    m.write_u64(0x1ffd, 99).unwrap();
    assert_eq!(m.read_u64(0x1ffd).unwrap(), 99);
    assert!(m.instruction(0).is_err());
}

#[test]
fn cstring_preserves_lossy_utf8_and_cap_across_adjacent_pages() {
    let mut m = GuestMemory::new();
    m.map_region(0x1000, PAGE_SIZE);
    m.map_region(0x2000, PAGE_SIZE);
    m.write_bytes(0x1ffe, &[b'a', 0xc3]).unwrap();
    m.write_bytes(0x2000, &[0xa9, 0xff, 0, b'z']).unwrap();
    assert_eq!(m.read_cstring(0x1ffe, 8).unwrap(), "aé\u{fffd}");
    assert_eq!(m.read_cstring(0x1ffe, 3).unwrap(), "aé");
    assert_eq!(m.read_cstring(0x1ffe, 2).unwrap(), "a\u{fffd}");
}

#[test]
fn cstring_stops_at_cap_or_first_unmapped_byte() {
    let mut m = GuestMemory::new();
    m.map_region(0x2000, PAGE_SIZE);
    assert_eq!(m.read_cstring(0x2000, 8).unwrap(), "");
    m.write_bytes(0x2ffe, b"xy").unwrap();
    assert_eq!(m.read_cstring(0x2ffe, 2).unwrap(), "xy");
    assert_eq!(
        m.read_cstring(0x2ffe, 3),
        Err(MemoryError::Unmapped {
            addr: 0x3000,
            len: 1
        }),
    );
    assert_eq!(m.read_cstring(u64::MAX, 0).unwrap(), "");
}

#[test]
fn same_set_guest_code_pages_fill_once_each_in_an_alternating_loop() {
    let a = 0x1000;
    let b = a + (32 * PAGE_SIZE);
    let mut m = GuestMemory::new();
    m.map_region(a, PAGE_SIZE);
    m.map_region(b, PAGE_SIZE);
    m.write_u32(a, 0x9100_0400).unwrap();
    m.write_u32(b, 0xd65f_03c0).unwrap();
    for _ in 0..8 {
        assert_eq!(m.instruction(a).unwrap(), 0x9100_0400);
        assert_eq!(m.instruction(b).unwrap(), 0xd65f_03c0);
    }
    assert_eq!(
        m.code_cache_fill_count(),
        2,
        "same-set pages should stay hot"
    );
}

#[test]
fn code_cache_cross_page_writes_do_not_evict_distinct_alias_tags() {
    let a = 0x1000;
    let b = a + (32 * PAGE_SIZE);
    let mut m = GuestMemory::new();
    m.map_region(a, PAGE_SIZE * 2);
    m.map_region(b, PAGE_SIZE * 2);
    m.write_u32(a + PAGE_SIZE - 4, 0x1122_3344).unwrap();
    m.write_u32(a + PAGE_SIZE, 0x4455_6677).unwrap();
    m.write_u32(b + PAGE_SIZE - 4, 0x1000_1000).unwrap();
    m.write_u32(b + PAGE_SIZE, 0x2000_2000).unwrap();
    for (pc, word) in [
        (a + PAGE_SIZE - 4, 0x1122_3344),
        (a + PAGE_SIZE, 0x4455_6677),
        (b + PAGE_SIZE - 4, 0x1000_1000),
        (b + PAGE_SIZE, 0x2000_2000),
    ] {
        assert_eq!(m.instruction(pc).unwrap(), word);
    }
    assert_eq!(m.code_cache_fill_count(), 4);
    m.write_u32(a + PAGE_SIZE - 2, 0xddcc_bbaa).unwrap();
    assert_eq!(m.instruction(b + PAGE_SIZE - 4).unwrap(), 0x1000_1000);
    assert_eq!(m.instruction(b + PAGE_SIZE).unwrap(), 0x2000_2000);
    assert_eq!(
        m.code_cache_fill_count(),
        4,
        "write only invalidates exact tags"
    );
    assert_eq!(m.instruction(a + PAGE_SIZE - 4).unwrap(), 0xbbaa_3344);
    assert_eq!(m.instruction(a + PAGE_SIZE).unwrap(), 0x4455_ddcc);
    assert_eq!(m.code_cache_fill_count(), 6);
}

#[test]
fn code_cache_release_and_reuse_does_not_restore_stale_code_or_alias() {
    let mut m = GuestMemory::new();
    let a = m.allocate_scratch(PAGE_SIZE).unwrap();
    let b = a + (32 * PAGE_SIZE);
    m.map_region(b, PAGE_SIZE);
    m.write_u32(a, 0x9100_0400).unwrap();
    m.write_u32(b, 0xd65f_03c0).unwrap();
    assert_eq!(m.instruction(a).unwrap(), 0x9100_0400);
    assert_eq!(m.instruction(b).unwrap(), 0xd65f_03c0);
    m.release_scratch(a);
    assert!(matches!(
        m.instruction(a),
        Err(MemoryError::Unmapped { .. })
    ));
    assert_eq!(m.instruction(b).unwrap(), 0xd65f_03c0);
    assert_eq!(m.code_cache_fill_count(), 2, "alias survives revocation");
    assert_eq!(m.allocate_scratch(PAGE_SIZE), Some(a));
    assert_eq!(
        m.instruction(a).unwrap(),
        0,
        "fresh sparse page has no old code"
    );
    m.write_u32(a, 0x5280_0540).unwrap();
    assert_eq!(m.instruction(a).unwrap(), 0x5280_0540);
    assert_eq!(m.instruction(b).unwrap(), 0xd65f_03c0);
    assert_eq!(m.code_cache_fill_count(), 3);
}
