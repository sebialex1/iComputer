//! Positive metadata for an optional guest function. Never binds or loads anything.

use super::{ImportKind, MachO, Reader, Section, Segment, Symbol};
use std::collections::BTreeMap;

const S_NON_LAZY_SYMBOL_POINTERS: u32 = 6;
const S_SYMBOL_STUBS: u32 = 8;
const S_ATTR_PURE_INSTRUCTIONS: u32 = 1 << 31;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Candidate {
    slot: u64,
    ordinal: i64,
    library: String,
}

fn file_offset(section: &Section, segments: &[Segment], executable: bool) -> Option<usize> {
    section.addr.checked_add(section.size)?;
    let fits = |seg: &Segment| {
        let start = section.addr.checked_sub(seg.vmaddr)?;
        let end = start.checked_add(section.size)?;
        (section.segname == seg.name
            && (seg.initprot & 4 != 0) == executable
            && end <= seg.vmsize
            && end <= seg.filesize
            && seg.fileoff.checked_add(start)? == u64::from(section.offset))
        .then_some(())
    };
    (segments.iter().filter(|s| fits(s).is_some()).count() == 1).then_some(section.offset as usize)
}

fn indexed<'a>(section: &Section, indirect: &'a [u32], stride: u64) -> Option<&'a [u32]> {
    if section.size % stride != 0 {
        return None;
    }
    let from = section.reserved1 as usize;
    let count = usize::try_from(section.size / stride).ok()?;
    indirect.get(from..from.checked_add(count)?)
}

fn arm64_stub_slot(r: &Reader<'_>, file: usize, pc: u64) -> Option<u64> {
    r.need(file, 12, "diagnostic marker function stub").ok()?;
    let (a, l, b) = (r.u32le(file), r.u32le(file + 4), r.u32le(file + 8));
    // Conventional linker stub: ADRP X16; LDR X16,[X16,#off]; BR X16.
    if a & 0x9f00_001f != 0x9000_0010 || l & 0xffc0_03ff != 0xf940_0210 || b != 0xd61f_0200 {
        return None;
    }
    let imm = ((a >> 29) & 3) | (((a >> 5) & 0x7ffff) << 2);
    let delta = (((imm as i32) << 11) >> 11) as i64 * 4096;
    (pc & !0xfff)
        .checked_add_signed(delta)?
        .checked_add(u64::from((l >> 10) & 0xfff) * 8)
}

pub(super) fn candidates(
    r: &Reader<'_>,
    sections: &[Section],
    segments: &[Segment],
    indirect: &[u32],
    symbols: &[Symbol],
    raw_nlist: &[(u8, u16)],
    libraries: &[String],
) -> BTreeMap<String, Candidate> {
    let mut pointers = BTreeMap::<u64, Option<u32>>::new();
    for section in sections
        .iter()
        .filter(|s| s.flags & 0xff == S_NON_LAZY_SYMBOL_POINTERS && s.addr % 8 == 0)
    {
        if file_offset(section, segments, false).is_none() {
            continue;
        }
        let Some(entries) = indexed(section, indirect, 8) else {
            continue;
        };
        for (i, &sym) in entries.iter().enumerate() {
            let at = section.addr + i as u64 * 8;
            pointers
                .entry(at)
                .and_modify(|previous| *previous = None)
                .or_insert(Some(sym));
        }
    }

    let mut verified = BTreeMap::<String, Option<Candidate>>::new();
    for section in sections.iter().filter(|s| {
        s.flags & 0xff == S_SYMBOL_STUBS
            && s.flags & S_ATTR_PURE_INSTRUCTIONS != 0
            && s.reserved2 == 12
            && s.addr % 4 == 0
    }) {
        let Some(file) = file_offset(section, segments, true) else {
            continue;
        };
        let Some(entries) = indexed(section, indirect, 12) else {
            continue;
        };
        for (i, &index) in entries.iter().enumerate() {
            let Some(sym) = symbols.get(index as usize) else {
                continue;
            };
            let (ty, desc) = raw_nlist[index as usize];
            // Ordinary undefined external, with a non-lazy non-weak reference.
            if ty != 1 || sym.section_ordinal != 0 || sym.value != 0 || desc & 0x00c7 != 0 {
                continue;
            }
            let ordinal = usize::from(desc >> 8);
            if !(1..=0xfd).contains(&ordinal) {
                continue;
            }
            let Some(library) = libraries.get(ordinal - 1) else {
                continue;
            };
            let Some(slot) = arm64_stub_slot(r, file + i * 12, section.addr + i as u64 * 12) else {
                continue;
            };
            if pointers.get(&slot) != Some(&Some(index)) {
                continue;
            }
            let candidate = Candidate {
                slot,
                ordinal: ordinal as i64,
                library: library.clone(),
            };
            verified
                .entry(sym.name.clone())
                .and_modify(|p| *p = None)
                .or_insert(Some(candidate));
        }
    }
    verified
        .into_iter()
        .filter_map(|(name, candidate)| Some((name, candidate?)))
        .collect()
}

impl MachO {
    /// Corroboration for an explicitly supported optional import. No result for
    /// lazy, weak, chained, stripped, flat or conflicting formats.
    pub fn verified_eager_function_library(&self, name: &str) -> Option<&str> {
        let c = self.eager_functions.get(name)?;
        if self.library_for_ordinal(c.ordinal) != Some(c.library.as_str()) {
            return None;
        }
        let mut count = [0u8; 4];
        for i in &self.imports {
            if i.name != name {
                if i.slot_vmaddr.is_some_and(|p| p.abs_diff(c.slot) < 8) {
                    return None;
                }
                continue;
            }
            if i.addend != 0 {
                return None;
            }
            let row = match (i.kind, i.slot_vmaddr, i.library_ordinal) {
                (ImportKind::Bind, Some(p), ordinal) if p == c.slot && ordinal == c.ordinal => 0,
                (ImportKind::Indirect, Some(p), 0) if p == c.slot => 1,
                (ImportKind::Indirect, None, 0) => 2,
                (ImportKind::UndefinedSymbol, None, 0) => 3,
                _ => return None,
            };
            count[row] = count[row].checked_add(1)?;
        }
        (count == [1; 4]).then_some(&c.library)
    }
}
