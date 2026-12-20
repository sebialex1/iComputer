mod code_cache;
#[cfg(test)]
mod mapping_perf;
mod page_index;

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
    pub(crate) fast_string_paths: bool,
    code: code_cache::CodeCache,
    #[cfg(test)]
    code_cache_fills: u64,
    pages: page_index::PageIndex,
    mapped: Vec<(u64, u64)>, // [start, end)
    /// prefix_end[i] = max end over mapped[..=i]; makes is_mapped O(log n).
    prefix_end: Vec<u64>,
    scratch: HashMap<u64, u64>,
}

impl GuestMemory {
    pub fn new() -> Self {
        Self {
            // memchr is observationally identical here; opt out with "0" only
            // when bisecting a suspected string-path incompatibility.
            fast_string_paths: std::env::var_os("WINEGLASS_FAST_STRING_PATHS").as_deref()
                != Some(std::ffi::OsStr::new("0")),
            ..Self::default()
        }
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
        self.rebuild_prefix();
    }
    fn rebuild_prefix(&mut self) {
        self.prefix_end.clear();
        let mut m = 0;
        for &(_, e) in &self.mapped {
            m = m.max(e);
            self.prefix_end.push(m);
        }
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
        self.rebuild_prefix();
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
        // Regions sorted by start: those with start <= addr form a prefix; a
        // region contains the range iff the prefix's max end covers it.
        let n = self.mapped.partition_point(|&(s, _)| s <= addr);
        n > 0 && end <= self.prefix_end[n - 1]
    }
    /// End of the mapped region containing `addr` with the greatest end, if any.
    /// Max end over regions with start <= addr; it contains addr iff it exceeds it.
    #[inline]
    fn mapped_end(&self, addr: u64) -> Option<u64> {
        let n = self.mapped.partition_point(|&(s, _)| s <= addr);
        let end = *self.prefix_end.get(n.checked_sub(1)?)?;
        (addr < end).then_some(end)
    }
    /// Single-page fast write: one mapping check, one page lookup, no Vec.
    #[inline]
    fn write_small<const N: usize>(&mut self, addr: u64, bytes: [u8; N]) -> MemResult<()> {
        let off = (addr & (PAGE_SIZE - 1)) as usize;
        if off + N > PAGE_SIZE as usize {
            return self.write_bytes(addr, &bytes);
        }
        if !self.is_mapped(addr, N as u64) {
            return Err(MemoryError::Unmapped {
                addr,
                len: N as u64,
            });
        }
        if let Some((base, len)) = self.reservation {
            if addr < base + len as u64 && base < addr + N as u64 {
                self.reservation = None;
            }
        }
        self.code.invalidate(addr / PAGE_SIZE);
        let p = self.page_mut(addr);
        p[off..off + N].copy_from_slice(&bytes);
        Ok(())
    }
    pub fn write_u8(&mut self, addr: u64, v: u8) -> MemResult<()> {
        self.write_small(addr, [v])
    }
    pub fn write_u16(&mut self, addr: u64, v: u16) -> MemResult<()> {
        self.write_small(addr, v.to_le_bytes())
    }
    fn page_mut(&mut self, addr: u64) -> &mut Box<[u8; 4096]> {
        self.pages.get_or_alloc(addr & !(PAGE_SIZE - 1))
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
    /// Copy like the libc memmove bridge: snapshot overlapping source and
    /// destination, and preserve its no-op behavior on an invalid source.
    pub(crate) fn move_bytes(&mut self, dst: u64, src: u64, len: usize) -> MemResult<()> {
        const SMALL: usize = 256;
        if len <= SMALL {
            if len == 0 || !self.is_mapped(src, len as u64) {
                return self.write_bytes(dst, &[]);
            }
            let mut snapshot = [0; SMALL];
            let mut at = src;
            let mut rest = &mut snapshot[..len];
            while !rest.is_empty() {
                let base = at & !(PAGE_SIZE - 1);
                let off = (at - base) as usize;
                let n = (PAGE_SIZE as usize - off).min(rest.len());
                if let Some(page) = self.pages.get(&base) {
                    rest[..n].copy_from_slice(&page[off..off + n]);
                }
                at += n as u64;
                rest = &mut rest[n..];
            }
            return self.write_bytes(dst, &snapshot[..len]);
        }
        let snapshot = self.read_bytes(src, len).unwrap_or_default();
        self.write_bytes(dst, &snapshot)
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
                None => out.resize(out.len() + n, 0),
            }
            cur += n as u64;
            remain -= n;
        }
        Ok(out)
    }

    /// Compare mapped guest ranges directly, with implicit zero-filled pages.
    pub(crate) fn compare_bytes(&self, left: u64, right: u64, len: u64) -> MemResult<i32> {
        if len == 0 {
            return Ok(0);
        }
        for addr in [left, right] {
            if !self.is_mapped(addr, len) {
                return Err(MemoryError::Unmapped { addr, len });
            }
        }
        if left == right {
            return Ok(0);
        }
        static ZERO: [u8; PAGE_SIZE as usize] = [0; PAGE_SIZE as usize];
        let mut index = 0;
        while index < len {
            let a = left + index;
            let b = right + index;
            let ao = a % PAGE_SIZE;
            let bo = b % PAGE_SIZE;
            let n = (len - index).min(PAGE_SIZE - ao).min(PAGE_SIZE - bo) as usize;
            let ap = self
                .pages
                .get(&(a - ao))
                .map(|p| p.as_ref())
                .unwrap_or(&ZERO);
            let bp = self
                .pages
                .get(&(b - bo))
                .map(|p| p.as_ref())
                .unwrap_or(&ZERO);
            let x = &ap[ao as usize..ao as usize + n];
            let y = &bp[bo as usize..bo as usize + n];
            if x != y {
                for (&a, &b) in x.iter().zip(y) {
                    if a != b {
                        return Ok(i32::from(a) - i32::from(b));
                    }
                }
            }
            index += n as u64;
        }
        Ok(0)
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
                    let found = if self.fast_string_paths && bytes.len() >= 16 {
                        memchr::memchr(needle, bytes)
                    } else {
                        bytes.iter().position(|&b| b == needle)
                    };
                    if let Some(i) = found {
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

    /// Snapshot exactly the requested mapped bytes into caller-owned storage.
    /// Fault before touching the destination, allowing alias-safe stack copies.
    pub(crate) fn read_into(&self, mut addr: u64, mut dst: &mut [u8]) -> MemResult<()> {
        if dst.is_empty() {
            return Ok(());
        }
        if !self.is_mapped(addr, dst.len() as u64) {
            return Err(MemoryError::Unmapped {
                addr,
                len: dst.len() as u64,
            });
        }
        while !dst.is_empty() {
            let base = addr & !(PAGE_SIZE - 1);
            let off = (addr - base) as usize;
            let take = dst.len().min(PAGE_SIZE as usize - off);
            let (out, rest) = dst.split_at_mut(take);
            if let Some(page) = self.pages.get(&base) {
                out.copy_from_slice(&page[off..off + take]);
            } else {
                out.fill(0);
            }
            addr += take as u64;
            dst = rest;
        }
        Ok(())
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
    pub fn read_u16(&self, addr: u64) -> MemResult<u16> {
        Ok(u16::from_le_bytes(self.read_array(addr)?))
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
        self.write_small(addr, v.to_le_bytes())
    }
    pub fn write_u64(&mut self, addr: u64, v: u64) -> MemResult<()> {
        self.write_small(addr, v.to_le_bytes())
    }
    /// Find a raw NUL within at most count mapped guest bytes, from addr.
    /// No UTF-8 conversion, allocations or reads beyond the first NUL.
    pub(crate) fn find_nul(&self, addr: u64, count: u64) -> MemResult<Option<u64>> {
        let mut scanned = 0;
        while scanned < count {
            // Previous iterations were clipped to a checked mapping end, so
            // this addition cannot overflow even at the top guest address.
            let cur = addr + scanned;
            let off = cur % PAGE_SIZE;
            let page_limit = (PAGE_SIZE - off).min(count - scanned);
            let take = if self.is_mapped(cur, page_limit) {
                page_limit
            } else {
                // A short mapped prefix may contain the terminator. Report an
                // unmapped byte only after consuming every mapped byte before it.
                let end = self
                    .mapped_end(cur)
                    .ok_or(MemoryError::Unmapped { addr: cur, len: 1 })?;
                (end - cur).min(page_limit)
            };
            let Some(page) = self.pages.get(&(cur - off)) else {
                return Ok(Some(scanned)); // Mapped sparse storage reads as zero.
            };
            let bytes = &page[off as usize..(off + take) as usize];
            let found = if self.fast_string_paths && bytes.len() >= 16 {
                memchr::memchr(0, bytes)
            } else {
                bytes.iter().position(|&b| b == 0)
            };
            if let Some(n) = found {
                return Ok(Some(scanned + n as u64));
            }
            scanned += take;
        }
        Ok(None)
    }

    /// Read a NUL-terminated string, capped to avoid runaway scans.
    pub fn read_cstring(&self, addr: u64, max: usize) -> MemResult<String> {
        let mut out = Vec::new();
        let mut cur = addr;
        while out.len() < max {
            // Validate only the part we may actually inspect. Adjacent and
            // overlapping mappings are allowed, and a NUL in this span must
            // succeed even if a later byte would fault.
            let end = self
                .mapped_end(cur)
                .ok_or(MemoryError::Unmapped { addr: cur, len: 1 })?;
            let off = (cur % PAGE_SIZE) as usize;
            let n = (end - cur)
                .min(PAGE_SIZE - off as u64)
                .min((max - out.len()) as u64) as usize;
            let Some(page) = self.pages.get(&(cur - off as u64)) else {
                // An unallocated mapped page reads as zero.
                break;
            };
            let bytes = &page[off..off + n];
            let nul = if self.fast_string_paths && bytes.len() >= 16 {
                memchr::memchr(0, bytes)
            } else {
                bytes.iter().position(|&b| b == 0)
            };
            let take = nul.unwrap_or(n);
            if out.is_empty() && (nul.is_some() || n == max) {
                return Ok(String::from_utf8_lossy(&bytes[..take]).into_owned());
            }
            out.extend_from_slice(&bytes[..take]);
            if nul.is_some() {
                break;
            }
            cur += n as u64;
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }
}

#[test]
fn short_memmove_matches_snapshot_with_overlap_sparse_pages_and_faults() {
    let mut m = GuestMemory::new();
    m.map_region(0x1000, 0x2000);
    m.write_bytes(0x1ffc, b"abcd").unwrap();
    // Copies the original bytes before writing, even across a sparse page.
    m.move_bytes(0x1fff, 0x1ffc, 7).unwrap();
    assert_eq!(m.read_bytes(0x1fff, 7).unwrap(), b"abcd\0\0\0");
    m.move_bytes(0x1ffd, 0x1fff, 7).unwrap();
    assert_eq!(m.read_bytes(0x1ffd, 7).unwrap(), b"abcd\0\0\0");
    m.reservation = Some((0x1ffd, 7));
    m.move_bytes(0x1fff, 0x3000, 1).unwrap();
    assert_eq!(m.reservation, None, "preserve legacy empty-write behavior");
    assert_eq!(m.read_bytes(0x1ffd, 7).unwrap(), b"abcd\0\0\0");
    assert_eq!(
        m.move_bytes(0x2fff, 0x1ffd, 2),
        Err(MemoryError::Unmapped {
            addr: 0x2fff,
            len: 2
        }),
    );
    m.write_u32(0x1100, 1).unwrap();
    m.write_u32(0x1200, 2).unwrap();
    assert_eq!(m.instruction(0x1100).unwrap(), 1);
    m.move_bytes(0x1100, 0x1200, 4).unwrap();
    assert_eq!(m.instruction(0x1100).unwrap(), 2);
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
fn raw_nul_search_preserves_boundaries_sparse_pages_and_inclusive_strlen_cap() {
    let mut m = GuestMemory::new();
    m.map_region(0x1ffe, 2);
    m.map_region(0x2000, 3);
    m.write_bytes(0x1ffe, &[0xc3, 0x9f]).unwrap();
    m.write_bytes(0x2000, &[0xff, 0, 0x41]).unwrap();
    assert_eq!(m.find_nul(0x1ffe, 3), Ok(None));
    assert_eq!(m.find_nul(0x1ffe, 16), Ok(Some(3)));
    assert_eq!(
        m.find_nul(0x2002, 16),
        Err(MemoryError::Unmapped {
            addr: 0x2003,
            len: 1
        }),
    );
    m.map_region(0x3000, 1);
    assert_eq!(m.find_nul(0x3000, u64::MAX), Ok(Some(0)));
    assert_eq!(m.find_nul(u64::MAX, 0), Ok(None));
    m.map_region(u64::MAX - 2, 4);
    m.write_bytes(u64::MAX - 2, b"xy").unwrap();
    assert_eq!(
        m.find_nul(u64::MAX - 2, 4),
        Err(MemoryError::Unmapped {
            addr: u64::MAX,
            len: 1
        }),
    );

    let start = 0x1_0000;
    m.map_region(start, 1_000_002);
    m.write_bytes(start, &vec![b'x'; 1_000_001]).unwrap();
    m.write_bytes(start + 1_000_000, b"\0").unwrap();
    assert_eq!(m.find_nul(start, 1_000_000), Ok(None));
    assert_eq!(m.find_nul(start, 1_000_001), Ok(Some(1_000_000)));
    m.write_bytes(start + 1_000_000, b"x").unwrap();
    assert_eq!(m.find_nul(start, 1_000_001), Ok(None));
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
fn cstring_handles_partial_overlaps_and_stops_before_a_hole() {
    let mut m = GuestMemory::new();
    m.map_region(0x20f0, 7);
    m.map_region(0x20f3, 5);
    m.map_region(0x20f9, 6);
    m.write_bytes(0x20f0, b"abcdEFG").unwrap();
    m.write_bytes(0x20f7, b"H").unwrap();
    assert_eq!(m.read_cstring(0x20f0, 8).unwrap(), "abcdEFGH");
    assert_eq!(
        m.read_cstring(0x20f0, 9),
        Err(MemoryError::Unmapped {
            addr: 0x20f8,
            len: 1,
        }),
    );
    m.write_bytes(0x20f7, b"\0").unwrap();
    assert_eq!(m.read_cstring(0x20f0, 1024).unwrap(), "abcdEFG");
    assert_eq!(m.read_cstring(0x20f9, 1024).unwrap(), "");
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

#[cfg(test)]
mod string_perf_tests {
    use super::*;
    #[test]
    fn fast_string_search_matches_scalar_at_all_fragment_boundaries() {
        let mut m = GuestMemory::new();
        // Adjacent small fragments intentionally do not authorize a single
        // read crossing them. The NUL walker may traverse them separately.
        m.map_region(0x1fe0, 0x20);
        m.map_region(0x2000, 0x37);
        m.map_region(0x2050, 0x3000);
        let a: Vec<_> = (0..32_u8).map(|i| i.wrapping_mul(7)).collect();
        let b: Vec<_> = (0..55_u8).map(|i| i.wrapping_mul(13)).collect();
        m.write_bytes(0x1fe0, &a).unwrap();
        m.write_bytes(0x2000, &b).unwrap();
        m.write_bytes(0x2050, &vec![0xb2; 6000]).unwrap();
        for at in [
            0x1fe0,
            0x1fe1,
            0x1ffa,
            0x1fff,
            0x2000,
            0x2032,
            0x2037,
            0x204f,
            0x2050,
            0x2fee,
            0x4000,
            u64::MAX - 1,
        ] {
            for n in [
                0,
                1,
                2,
                7,
                19,
                25,
                32,
                55,
                80,
                1024,
                4096,
                6000,
                8001,
                u64::MAX,
            ] {
                m.fast_string_paths = false;
                let scalar = m.find_nul(at, n);
                m.fast_string_paths = true;
                assert_eq!(m.find_nul(at, n), scalar, "NUL {at:#x} limit {n}");
                for pos in [0, 1, 17, 31, 54, 1025, 4096, u64::MAX] {
                    for byte in [0, 1, 0x4f, 0x52, 0xb2, 0xff] {
                        m.fast_string_paths = false;
                        let scalar = m.find_byte(at, n, pos, byte);
                        m.fast_string_paths = true;
                        assert_eq!(
                            m.find_byte(at, n, pos, byte),
                            scalar,
                            "byte {at:#x}/{n}/{pos}/{byte}"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod fastpath_tests {
    use super::*;
    #[test]
    fn overlapping_regions_and_typed_writes() {
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 0x10000);
        m.map_region(0x2000, 0x1000);
        m.map_region(0x40000, 0x1000);
        assert!(m.is_mapped(0x5000, 0x100));
        assert!(!m.is_mapped(0x11000, 1));
        assert!(!m.is_mapped(0x30000, 1));
        assert!(m.is_mapped(0x40ff8, 8));
        assert!(!m.is_mapped(0x40ff8, 9));
        m.write_u8(0x1000, 7).unwrap();
        m.write_u16(0x1002, 0xbeef).unwrap();
        m.write_u32(0x1ffe, 0x01020304).unwrap(); // page-crossing
        m.write_u64(0x3000, 0x1122334455667788).unwrap();
        assert_eq!(m.read_u8(0x1000).unwrap(), 7);
        assert_eq!(m.read_u16(0x1002).unwrap(), 0xbeef);
        assert_eq!(m.read_u32(0x1ffe).unwrap(), 0x01020304);
        assert_eq!(m.read_u64(0x3000).unwrap(), 0x1122334455667788);
        assert!(m.write_u16(0x30000, 1).is_err());
        m.reservation = Some((0x3000, 8));
        m.write_u8(0x3004, 1).unwrap();
        assert!(m.reservation.is_none());
    }
}

#[cfg(test)]
mod memory_fastpath_bench {
    use super::*;
    use std::time::Instant;
    fn time<F: FnMut()>(name: &str, iters: u32, mut f: F) {
        f();
        let t = Instant::now();
        for _ in 0..iters {
            f();
        }
        let ns = t.elapsed().as_nanos() as f64 / f64::from(iters);
        println!("BENCH {name}: {ns:.0} ns/iter");
    }
    /// Run: cargo test -p wineglass-runtime --offline --locked memory_fastpath_bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn guest_memory_microbench() {
        let mut m = GuestMemory::new();
        // Many mapped fragments make linear region scans visible.
        for i in 0..200u64 {
            m.map_region(0x1000_0000 + i * 0x10_0000, 0x8_0000);
        }
        m.map_region(0x2000, 0x40000);
        let big = vec![0xa5u8; 64 * 1024];
        m.write_bytes(0x2000, &big).unwrap();
        let mut s = vec![b'x'; 300];
        s.push(0);
        m.write_bytes(0x5000, &s).unwrap();
        let mut sink = 0usize;
        time("read_cstring_300B", 20000, || {
            sink += m.read_cstring(0x5000, 4096).unwrap().len();
        });
        time("find_nul_300B", 20000, || {
            sink += m.find_nul(0x5000, 4096).unwrap().unwrap_or(0) as usize;
        });
        time("read_cstring_20KB_multipage", 2000, || {
            m.write_bytes(0x9000, &vec![b'y'; 20000]).unwrap();
            m.write_bytes(0x9000 + 20000, &[0]).unwrap();
            sink += m.read_cstring(0x9000, 1 << 20).unwrap().len();
        });
        time("read_bytes_64KB", 2000, || {
            sink += m.read_bytes(0x2000, 65536).unwrap().len();
        });
        time("write_bytes_64KB", 2000, || {
            m.write_bytes(0x2000, &big).unwrap();
        });
        time("move_bytes_16KB", 2000, || {
            m.move_bytes(0x2100, 0x2000, 16384).unwrap();
        });
        time("read_u64_x1000", 2000, || {
            for i in 0..1000u64 {
                sink = sink.wrapping_add(m.read_u64(0x2000 + i * 8).unwrap() as usize);
            }
        });
        time("write_u32_x1000", 2000, || {
            for i in 0..1000u64 {
                m.write_u32(0x2000 + i * 4, i as u32).unwrap();
            }
        });
        println!("sink {sink}");
    }
}
