//! Pure parsers for the data a C++ unwinder needs on ARM64 Mach-O: the
//! `__unwind_info` compact-unwind section and the Itanium-ABI LSDA (language
//! specific data area) call-site/action tables.
//!
//! Scope: parsing and lookup only. No `__cxa_*` / `_Unwind_*` stubs are
//! registered here; actually running two-phase unwinding needs register-state
//! restore in the CPU backend (see docs/android-port-handoff/agents/cxx_exceptions.md).

#![allow(dead_code)]

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum UnwindError {
    Truncated,
    BadVersion(u32),
    BadKind(u32),
    UnsupportedEncoding(u8),
}

impl fmt::Display for UnwindError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

type Result<T> = std::result::Result<T, UnwindError>;

fn u16_at(b: &[u8], o: usize) -> Result<u16> {
    let s = b
        .get(o..o.checked_add(2).ok_or(UnwindError::Truncated)?)
        .ok_or(UnwindError::Truncated)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}
fn u32_at(b: &[u8], o: usize) -> Result<u32> {
    let s = b
        .get(o..o.checked_add(4).ok_or(UnwindError::Truncated)?)
        .ok_or(UnwindError::Truncated)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
fn u64_at(b: &[u8], o: usize) -> Result<u64> {
    let s = b
        .get(o..o.checked_add(8).ok_or(UnwindError::Truncated)?)
        .ok_or(UnwindError::Truncated)?;
    Ok(u64::from_le_bytes(s.try_into().unwrap()))
}

pub(crate) fn read_uleb(b: &[u8], pos: &mut usize) -> Result<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *b.get(*pos).ok_or(UnwindError::Truncated)?;
        *pos += 1;
        if shift < 64 {
            result |= u64::from(byte & 0x7f) << shift;
        }
        shift += 7;
        if byte & 0x80 == 0 {
            return Ok(result);
        }
    }
}

pub(crate) fn read_sleb(b: &[u8], pos: &mut usize) -> Result<i64> {
    let mut result = 0i64;
    let mut shift = 0u32;
    loop {
        let byte = *b.get(*pos).ok_or(UnwindError::Truncated)?;
        *pos += 1;
        if shift < 64 {
            result |= i64::from(byte & 0x7f) << shift;
        }
        shift += 7;
        if byte & 0x80 == 0 {
            if shift < 64 && byte & 0x40 != 0 {
                result |= -1i64 << shift;
            }
            return Ok(result);
        }
    }
}

// ---------------------------------------------------------------- compact unwind

pub(crate) const UNWIND_ARM64_MODE_MASK: u32 = 0x0F00_0000;
pub(crate) const UNWIND_ARM64_MODE_FRAMELESS: u32 = 0x0200_0000;
pub(crate) const UNWIND_ARM64_MODE_DWARF: u32 = 0x0300_0000;
pub(crate) const UNWIND_ARM64_MODE_FRAME: u32 = 0x0400_0000;
pub(crate) const UNWIND_HAS_LSDA: u32 = 0x4000_0000;
pub(crate) const UNWIND_PERSONALITY_MASK: u32 = 0x3000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompactMode {
    None,
    Frameless { stack_size: u32 },
    Dwarf { fde_offset: u32 },
    Frame { saved_pairs: u32 },
    Unknown(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CompactEntry {
    pub encoding: u32,
    /// Image-relative function start (from the index/page entry).
    pub function_offset: u32,
    pub mode: CompactMode,
    /// 1-based personality index (0 = none).
    pub personality_index: u32,
    pub has_lsda: bool,
}

pub(crate) fn decode_arm64_encoding(encoding: u32, function_offset: u32) -> CompactEntry {
    let mode = match encoding & UNWIND_ARM64_MODE_MASK {
        0 => CompactMode::None,
        UNWIND_ARM64_MODE_FRAMELESS => CompactMode::Frameless {
            stack_size: ((encoding >> 12) & 0xfff) * 16,
        },
        UNWIND_ARM64_MODE_DWARF => CompactMode::Dwarf {
            fde_offset: encoding & 0x00ff_ffff,
        },
        UNWIND_ARM64_MODE_FRAME => CompactMode::Frame {
            saved_pairs: encoding & 0x1ff,
        },
        other => CompactMode::Unknown(other),
    };
    CompactEntry {
        encoding,
        function_offset,
        mode,
        personality_index: (encoding & UNWIND_PERSONALITY_MASK) >> 28,
        has_lsda: encoding & UNWIND_HAS_LSDA != 0,
    }
}

/// View over a `__TEXT,__unwind_info` section.
pub(crate) struct UnwindInfo<'a> {
    data: &'a [u8],
    common_off: usize,
    common_count: usize,
    pers_off: usize,
    pers_count: usize,
    index_off: usize,
    index_count: usize,
}

impl<'a> UnwindInfo<'a> {
    pub(crate) fn parse(data: &'a [u8]) -> Result<Self> {
        let version = u32_at(data, 0)?;
        if version != 1 {
            return Err(UnwindError::BadVersion(version));
        }
        let me = Self {
            data,
            common_off: u32_at(data, 4)? as usize,
            common_count: u32_at(data, 8)? as usize,
            pers_off: u32_at(data, 12)? as usize,
            pers_count: u32_at(data, 16)? as usize,
            index_off: u32_at(data, 20)? as usize,
            index_count: u32_at(data, 24)? as usize,
        };
        // Validate that the arrays lie inside the section.
        u32_at(
            data,
            me.index_off
                .saturating_add(me.index_count.saturating_mul(12))
                .saturating_sub(4),
        )?;
        Ok(me)
    }

    /// Image-relative offsets of personality-pointer slots (GOT entries).
    pub(crate) fn personality_slots(&self) -> Result<Vec<u32>> {
        (0..self.pers_count)
            .map(|i| u32_at(self.data, self.pers_off + i * 4))
            .collect()
    }

    fn index_entry(&self, i: usize) -> Result<(u32, u32, u32)> {
        let o = self.index_off + i * 12;
        Ok((
            u32_at(self.data, o)?,
            u32_at(self.data, o + 4)?,
            u32_at(self.data, o + 8)?,
        ))
    }

    fn common_encoding(&self, i: usize) -> Result<u32> {
        if i >= self.common_count {
            return Err(UnwindError::Truncated);
        }
        u32_at(self.data, self.common_off + i * 4)
    }

    /// Look up the compact entry covering image-relative `pc_offset`.
    /// Returns None when the pc is outside every indexed function range.
    pub(crate) fn lookup(&self, pc_offset: u32) -> Result<Option<CompactEntry>> {
        if self.index_count < 2 {
            return Ok(None);
        }
        // Last index entry is a sentinel marking the end of the covered range.
        let (sentinel, _, _) = self.index_entry(self.index_count - 1)?;
        let (first, _, _) = self.index_entry(0)?;
        if pc_offset < first || pc_offset >= sentinel {
            return Ok(None);
        }
        let (mut lo, mut hi) = (0usize, self.index_count - 1);
        while lo + 1 < hi {
            let mid = (lo + hi) / 2;
            if self.index_entry(mid)?.0 <= pc_offset {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        let (page_base, page_off, _) = self.index_entry(lo)?;
        if page_off == 0 {
            return Ok(None);
        }
        let page = page_off as usize;
        let kind = u32_at(self.data, page)?;
        let entry_page_off = u16_at(self.data, page + 4)? as usize;
        let entry_count = u16_at(self.data, page + 6)? as usize;
        match kind {
            2 => {
                // regular: (functionOffset, encoding) pairs
                let base = page + entry_page_off;
                let mut best: Option<(u32, u32)> = None;
                for i in 0..entry_count {
                    let f = u32_at(self.data, base + i * 8)?;
                    if f <= pc_offset {
                        best = Some((f, u32_at(self.data, base + i * 8 + 4)?));
                    } else {
                        break;
                    }
                }
                Ok(best.map(|(f, e)| decode_arm64_encoding(e, f)))
            }
            3 => {
                let enc_page_off = u16_at(self.data, page + 8)? as usize;
                let enc_count = u16_at(self.data, page + 10)? as usize;
                let base = page + entry_page_off;
                let mut best: Option<u32> = None;
                for i in 0..entry_count {
                    let e = u32_at(self.data, base + i * 4)?;
                    if page_base.wrapping_add(e & 0x00ff_ffff) <= pc_offset {
                        best = Some(e);
                    } else {
                        break;
                    }
                }
                let Some(e) = best else { return Ok(None) };
                let idx = (e >> 24) as usize;
                let func = page_base.wrapping_add(e & 0x00ff_ffff);
                let encoding = if idx < self.common_count {
                    self.common_encoding(idx)?
                } else {
                    let local = idx - self.common_count;
                    if local >= enc_count {
                        return Err(UnwindError::Truncated);
                    }
                    u32_at(self.data, page + enc_page_off + local * 4)?
                };
                Ok(Some(decode_arm64_encoding(encoding, func)))
            }
            other => Err(UnwindError::BadKind(other)),
        }
    }

    /// LSDA image offset for a function start, from the first-level LSDA array.
    pub(crate) fn lsda_for_function(&self, function_offset: u32) -> Result<Option<u32>> {
        for i in 0..self.index_count.saturating_sub(1) {
            let (_, _, lsda_start) = self.index_entry(i)?;
            let (_, _, lsda_end) = self.index_entry(i + 1)?;
            let mut o = lsda_start as usize;
            while o < lsda_end as usize {
                if u32_at(self.data, o)? == function_offset {
                    return Ok(Some(u32_at(self.data, o + 4)?));
                }
                o += 8;
            }
        }
        Ok(None)
    }
}

// ---------------------------------------------------------------- LSDA

pub(crate) const DW_EH_PE_OMIT: u8 = 0xff;

/// Read a DWARF EH encoded pointer. Only absolute (application 0) values are
/// supported; pcrel/datarel need the section address and are rejected.
pub(crate) fn read_encoded(b: &[u8], pos: &mut usize, enc: u8) -> Result<u64> {
    if enc & 0x70 != 0 {
        return Err(UnwindError::UnsupportedEncoding(enc));
    }
    let start = *pos;
    let v = match enc & 0x0f {
        0x00 | 0x04 | 0x0c => {
            let v = u64_at(b, start)?;
            *pos += 8;
            v
        }
        0x01 => read_uleb(b, pos)?,
        0x09 => read_sleb(b, pos)? as u64,
        0x02 => {
            let v = u64::from(u16_at(b, start)?);
            *pos += 2;
            v
        }
        0x03 => {
            let v = u64::from(u32_at(b, start)?);
            *pos += 4;
            v
        }
        0x0a => {
            let v = i64::from(u16_at(b, start)? as i16) as u64;
            *pos += 2;
            v
        }
        0x0b => {
            let v = i64::from(u32_at(b, start)? as i32) as u64;
            *pos += 4;
            v
        }
        _ => return Err(UnwindError::UnsupportedEncoding(enc)),
    };
    Ok(v)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CallSite {
    pub start: u64,
    pub len: u64,
    /// 0 = no landing pad (call may not throw into this frame).
    pub landing_pad: u64,
    /// 0 = cleanup-only/no action; otherwise 1-based byte offset into action table.
    pub action: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lsda {
    pub lpstart: Option<u64>,
    pub ttype_encoding: u8,
    /// Offset (within the LSDA slice) of the type table base, when present.
    pub ttype_base: Option<usize>,
    pub call_sites: Vec<CallSite>,
    /// Offset within the LSDA slice where the action table begins.
    pub action_table: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Action {
    /// >0 catch clause (type-table index), 0 cleanup, <0 exception spec.
    pub filter: i64,
    /// Offset of the next action, or None at chain end.
    pub next: Option<usize>,
}

impl Lsda {
    pub(crate) fn parse(b: &[u8]) -> Result<Self> {
        let mut pos = 0usize;
        let lp_enc = *b.get(pos).ok_or(UnwindError::Truncated)?;
        pos += 1;
        let lpstart = if lp_enc != DW_EH_PE_OMIT {
            Some(read_encoded(b, &mut pos, lp_enc)?)
        } else {
            None
        };
        let tt_enc = *b.get(pos).ok_or(UnwindError::Truncated)?;
        pos += 1;
        let ttype_base = if tt_enc != DW_EH_PE_OMIT {
            let off = read_uleb(b, &mut pos)? as usize;
            Some(pos.checked_add(off).ok_or(UnwindError::Truncated)?)
        } else {
            None
        };
        let cs_enc = *b.get(pos).ok_or(UnwindError::Truncated)?;
        pos += 1;
        let cs_len = read_uleb(b, &mut pos)? as usize;
        let cs_end = pos.checked_add(cs_len).ok_or(UnwindError::Truncated)?;
        if cs_end > b.len() {
            return Err(UnwindError::Truncated);
        }
        let mut call_sites = Vec::new();
        while pos < cs_end {
            let start = read_encoded(b, &mut pos, cs_enc)?;
            let len = read_encoded(b, &mut pos, cs_enc)?;
            let landing_pad = read_encoded(b, &mut pos, cs_enc)?;
            let action = read_uleb(b, &mut pos)?;
            call_sites.push(CallSite {
                start,
                len,
                landing_pad,
                action,
            });
        }
        Ok(Self {
            lpstart,
            ttype_encoding: tt_enc,
            ttype_base,
            call_sites,
            action_table: cs_end,
        })
    }

    /// Call site covering `ip_offset` (relative to the function / LPStart).
    pub(crate) fn find_call_site(&self, ip_offset: u64) -> Option<&CallSite> {
        self.call_sites
            .iter()
            .find(|c| ip_offset >= c.start && ip_offset < c.start.saturating_add(c.len))
    }

    /// Decode the action record at the 1-based `action` value from a call site.
    pub(crate) fn action_at(&self, b: &[u8], action: u64) -> Result<Action> {
        let rec = self.action_table + action as usize - 1;
        let mut pos = rec;
        let filter = read_sleb(b, &mut pos)?;
        let disp_pos = pos;
        let disp = read_sleb(b, &mut pos)?;
        let next = if disp == 0 {
            None
        } else {
            Some((disp_pos as i64 + disp) as usize - self.action_table + 1)
        };
        Ok(Action { filter, next })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p32(v: &mut Vec<u8>, x: u32) {
        v.extend_from_slice(&x.to_le_bytes());
    }

    #[test]
    fn leb_roundtrip() {
        let mut p = 0;
        assert_eq!(read_uleb(&[0xe5, 0x8e, 0x26], &mut p).unwrap(), 624485);
        let mut p = 0;
        assert_eq!(read_sleb(&[0x7f], &mut p).unwrap(), -1);
        let mut p = 0;
        assert_eq!(read_sleb(&[0x80, 0x7f], &mut p).unwrap(), -128);
        let mut p = 0;
        assert_eq!(read_uleb(&[0x80], &mut p), Err(UnwindError::Truncated));
    }

    #[test]
    fn decodes_arm64_encodings() {
        let e = decode_arm64_encoding(0x0200_3000 | UNWIND_HAS_LSDA | 0x1000_0000, 0x10);
        assert_eq!(e.mode, CompactMode::Frameless { stack_size: 3 * 16 });
        assert!(e.has_lsda);
        assert_eq!(e.personality_index, 1);
        assert_eq!(
            decode_arm64_encoding(0x0400_0003, 0).mode,
            CompactMode::Frame { saved_pairs: 3 }
        );
        assert_eq!(
            decode_arm64_encoding(0x0300_0abc, 0).mode,
            CompactMode::Dwarf { fde_offset: 0xabc }
        );
    }

    /// Fixture: one compressed page, one regular page, one common encoding.
    fn fixture() -> Vec<u8> {
        let mut v = Vec::new();
        // header 28 bytes; common enc @28 (1); personality @32 (1); index @36 (3 entries = 36 bytes)
        for x in [1u32, 28, 1, 32, 1, 36, 3] {
            p32(&mut v, x);
        }
        p32(&mut v, 0x0400_0000); // common[0]: frame
        p32(&mut v, 0x4000); // personality slot
                             // index: [0x1000 -> compressed page @84, lsda arr @120..128], [0x2000 -> regular @108], sentinel 0x3000
        let comp_page = 36 + 36; // 72
        assert_eq!(v.len(), 36);
        let _ = comp_page;
        for (f, pg, l) in [
            (0x1000u32, 72u32, 112u32),
            (0x2000, 96, 120),
            (0x3000, 0, 120),
        ] {
            p32(&mut v, f);
            p32(&mut v, pg);
            p32(&mut v, l);
        }
        assert_eq!(v.len(), 72);
        // compressed page @72: kind3, entryOff 12, count 2, encOff 20, encCount 1
        p32(&mut v, 3);
        v.extend_from_slice(&[12, 0, 2, 0, 20, 0, 1, 0]);
        // entries @84 ... must be at page+12 = 84
        assert_eq!(v.len(), 84);
        p32(&mut v, 0x0000_0000); // idx0 (common), off 0
        p32(&mut v, (1u32 << 24) | 0x100); // idx1 (page local 0), off 0x100
                                           // page encodings @92 -> page+20 = 92
        p32(&mut v, 0x0200_2000);
        assert_eq!(v.len(), 96);
        // regular page @96: kind 2, entryOff 8, count 1
        p32(&mut v, 2);
        v.extend_from_slice(&[8, 0, 1, 0]);
        // pad to 108? entries at page+8 = 104
        p32(&mut v, 0x2000);
        p32(&mut v, 0x0300_0042);
        // v.len()==112; LSDA arrays @112 for first page (8 bytes) and @120 empty
        p32(&mut v, 0x1100);
        p32(&mut v, 0x5000);
        v
    }

    #[test]
    fn looks_up_compressed_and_regular_pages() {
        let data = fixture();
        let ui = UnwindInfo::parse(&data).unwrap();
        assert_eq!(ui.personality_slots().unwrap(), vec![0x4000]);
        let a = ui.lookup(0x1010).unwrap().unwrap();
        assert_eq!(
            (a.function_offset, a.mode),
            (0x1000, CompactMode::Frame { saved_pairs: 0 })
        );
        let b = ui.lookup(0x1100).unwrap().unwrap();
        assert_eq!(b.function_offset, 0x1100);
        assert_eq!(
            b.mode,
            CompactMode::Frameless {
                stack_size: 0x2000u32 >> 12 << 4
            }
        );
        let c = ui.lookup(0x2abc).unwrap().unwrap();
        assert_eq!(c.mode, CompactMode::Dwarf { fde_offset: 0x42 });
        assert_eq!(ui.lookup(0xfff).unwrap(), None);
        assert_eq!(ui.lookup(0x3000).unwrap(), None);
        assert_eq!(ui.lsda_for_function(0x1100).unwrap(), Some(0x5000));
        assert_eq!(ui.lsda_for_function(0x9999).unwrap(), None);
    }

    #[test]
    fn rejects_bad_headers() {
        assert_eq!(UnwindInfo::parse(&[]).err(), Some(UnwindError::Truncated));
        let mut d = fixture();
        d[0] = 9;
        assert_eq!(
            UnwindInfo::parse(&d).err(),
            Some(UnwindError::BadVersion(9))
        );
        assert!(UnwindInfo::parse(&fixture()[..30]).is_err());
    }

    #[test]
    fn parses_lsda_call_sites_and_actions() {
        // lpstart omit, ttype omit, callsite udata4, len = 2 entries * 13 bytes
        let mut b = vec![0xff, 0xff, 0x03, 26];
        for (s, l, lp, a) in [(0u32, 8u32, 0x40u32, 1u8), (8, 4, 0, 0)] {
            p32(&mut b, s);
            p32(&mut b, l);
            p32(&mut b, lp);
            b.push(a);
        }
        // action table: filter 1 next 0 ; (chain) filter 2 next -> back 2 bytes
        b.extend_from_slice(&[1, 0, 0x7f & 0x7f, 0x7e]);
        let l = Lsda::parse(&b).unwrap();
        assert_eq!(l.lpstart, None);
        assert_eq!(l.call_sites.len(), 2);
        let cs = l.find_call_site(5).unwrap();
        assert_eq!((cs.landing_pad, cs.action), (0x40, 1));
        assert_eq!(l.find_call_site(8).unwrap().landing_pad, 0);
        assert!(l.find_call_site(12).is_none());
        let a = l.action_at(&b, 1).unwrap();
        assert_eq!(
            a,
            Action {
                filter: 1,
                next: None
            }
        );
    }

    #[test]
    fn lsda_rejects_truncation_and_pcrel() {
        assert!(Lsda::parse(&[0xff, 0xff, 0x03, 50]).is_err());
        assert_eq!(
            Lsda::parse(&[0x1b, 0, 0, 0, 0, 0, 0, 0]).err(),
            Some(UnwindError::UnsupportedEncoding(0x1b))
        );
    }
}
