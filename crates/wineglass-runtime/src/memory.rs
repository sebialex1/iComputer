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
    pages: HashMap<u64, Box<[u8; 4096]>>,
    mapped: Vec<(u64, u64)>, // [start, end)
}

impl GuestMemory {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn map_region(&mut self, start: u64, size: u64) {
        if size == 0 {
            return;
        }
        let end = start.saturating_add(size);
        self.mapped.push((start, end));
        self.mapped.sort();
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
        while !data.is_empty() {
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
    pub fn read_u32(&self, addr: u64) -> MemResult<u32> {
        let b = self.read_bytes(addr, 4)?;
        Ok(u32::from_le_bytes(b.try_into().unwrap()))
    }
    pub fn read_u64(&self, addr: u64) -> MemResult<u64> {
        let b = self.read_bytes(addr, 8)?;
        Ok(u64::from_le_bytes(b.try_into().unwrap()))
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
            let b = self.read_bytes(cur, 1)?;
            if b[0] == 0 {
                break;
            }
            out.push(b[0]);
            cur += 1;
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }
}
