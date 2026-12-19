//! Clean-room 64-bit Mach-O parser for iComputer/Wineglass.
//!
//! Parses public Mach-O structures only. No Apple binaries are embedded or
//! required. Encrypted images (cryptid != 0) are rejected explicitly; this
//! crate never attempts decryption or DRM bypass.

mod eager_function;

use std::collections::BTreeMap;
use std::fmt;

pub const CPU_TYPE_ARM64: u32 = 0x0100_000C;
pub const CPU_TYPE_X86_64: u32 = 0x0100_0007;

const MH_MAGIC_64: u32 = 0xFEED_FACF;
const FAT_MAGIC: u32 = 0xCAFE_BABE;
const FAT_CIGAM: u32 = 0xBEBA_FECA;

const LC_SEGMENT_64: u32 = 0x19;
const LC_SYMTAB: u32 = 0x2;
const LC_THREAD: u32 = 0x4;
const LC_UNIXTHREAD: u32 = 0x5;
const LC_LOAD_DYLIB: u32 = 0xC;
const LC_ID_DYLIB: u32 = 0xD;
const LC_DYSYMTAB: u32 = 0xB;
const LC_DYLD_INFO: u32 = 0x22;
const LC_ENCRYPTION_INFO_64: u32 = 0x2C;
const LC_LOAD_WEAK_DYLIB: u32 = 0x18 | 0x8000_0000;
const LC_REEXPORT_DYLIB: u32 = 0x1F;
const LC_LOAD_UPWARD_DYLIB: u32 = 0x23;
const LC_DYLD_INFO_ONLY: u32 = 0x8000_0022;
const LC_MAIN: u32 = 0x8000_0028;
const LC_DYLD_CHAINED_FIXUPS: u32 = 0x8000_0034;
const LC_DYLD_EXPORTS_TRIE: u32 = 0x8000_0033;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachoError {
    TooSmall {
        len: usize,
    },
    BadMagic {
        magic: u32,
    },
    FatBadMagic {
        magic: u32,
    },
    NoArm64Slice {
        arches: Vec<u32>,
    },
    UnsupportedArch {
        cpu_type: u32,
    },
    Truncated {
        offset: usize,
        need: usize,
        len: usize,
        what: &'static str,
    },
    BadLoadCommand {
        index: usize,
        cmd: u32,
        cmdsize: u32,
    },
    StringOutOfBounds {
        offset: usize,
    },
    Encrypted {
        cryptid: u32,
        cryptoff: u32,
        cryptsize: u32,
    },
    UnsupportedBindOpcode {
        offset: usize,
        opcode: u8,
    },
    InvalidUleb {
        offset: usize,
    },
}

impl fmt::Display for MachoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooSmall { len } => write!(f, "file too small ({len} bytes) to be a Mach-O"),
            Self::BadMagic { magic } => write!(f, "bad Mach-O magic 0x{magic:08x}"),
            Self::FatBadMagic { magic } => write!(f, "bad fat Mach-O magic 0x{magic:08x}"),
            Self::NoArm64Slice { arches } => {
                write!(f, "fat binary has no arm64 slice (present cputypes: {arches:08x?})")
            }
            Self::UnsupportedArch { cpu_type } => {
                write!(f, "unsupported cpu_type 0x{cpu_type:08x} (phase 1 supports arm64 only)")
            }
            Self::Truncated { offset, need, len, what } => {
                write!(f, "truncated {what}: need {need} bytes at {offset}, file is {len} bytes")
            }
            Self::BadLoadCommand { index, cmd, cmdsize } => {
                write!(f, "bad load command #{index}: cmd=0x{cmd:x} cmdsize={cmdsize}")
            }
            Self::StringOutOfBounds { offset } => write!(f, "string offset {offset} out of bounds"),
            Self::Encrypted { cryptid, cryptoff, cryptsize } => write!(
                f,
                "encrypted Mach-O rejected (cryptid={cryptid} cryptoff={cryptoff} cryptsize={cryptsize}); Wineglass does not bypass FairPlay/DRM"
            ),
            Self::UnsupportedBindOpcode { offset, opcode } => {
                write!(f, "unsupported dyld bind opcode 0x{opcode:02x} at file offset {offset}")
            }
            Self::InvalidUleb { offset } => write!(f, "invalid ULEB128 at file offset {offset}"),
        }
    }
}
impl std::error::Error for MachoError {}

type Result<T> = std::result::Result<T, MachoError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub name: String,
    pub vmaddr: u64,
    pub vmsize: u64,
    pub fileoff: u64,
    pub filesize: u64,
    pub maxprot: u32,
    pub initprot: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub segname: String,
    pub addr: u64,
    pub size: u64,
    pub offset: u32,
    pub align: u32,
    pub flags: u32,
    pub reserved1: u32,
    pub reserved2: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportKind {
    Bind,
    LazyBind,
    WeakBind,
    UndefinedSymbol,
    Indirect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    pub name: String,
    pub library_ordinal: i64,
    pub kind: ImportKind,
    pub slot_vmaddr: Option<u64>,
    pub addend: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub value: u64,
    pub section_ordinal: u8,
    pub is_undefined: bool,
    pub is_external: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptionInfo {
    pub cryptoff: u32,
    pub cryptsize: u32,
    pub cryptid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rebase {
    pub slot_vmaddr: u64,
    pub target_vmaddr: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachO {
    pub arch_name: String,
    pub cpu_type: u32,
    pub cpu_subtype: u32,
    pub file_type: u32,
    pub is_fat: bool,
    pub thin_offset: usize,
    pub segments: Vec<Segment>,
    pub sections: Vec<Section>,
    pub libraries: Vec<String>,
    pub imports: Vec<Import>,
    pub rebases: Vec<Rebase>,
    pub symbols: Vec<Symbol>,
    /// Virtual address of the entry point if known (LC_MAIN / LC_UNIXTHREAD).
    pub entry_point: Option<u64>,
    pub encryption: Option<EncryptionInfo>,
    pub has_chained_fixups: bool,
    pub has_dyld_info: bool,
    pub platform: Option<u32>,
    pub load_command_count: usize,
    eager_functions: BTreeMap<String, eager_function::Candidate>,
}

impl MachO {
    pub fn segment_by_name(&self, name: &str) -> Option<&Segment> {
        self.segments.iter().find(|s| s.name == name)
    }
    /// Library name for a dyld ordinal (1-based; 0 = self, negative = special).
    pub fn library_for_ordinal(&self, ordinal: i64) -> Option<&str> {
        if ordinal <= 0 {
            return None;
        }
        self.libraries
            .get((ordinal - 1) as usize)
            .map(|s| s.as_str())
    }
    pub fn import_names(&self) -> Vec<&str> {
        self.imports.iter().map(|i| i.name.as_str()).collect()
    }
    pub fn is_encrypted(&self) -> bool {
        self.encryption
            .as_ref()
            .map(|e| e.cryptid != 0)
            .unwrap_or(false)
    }
}

struct Reader<'a> {
    data: &'a [u8],
    base: usize,
}
impl<'a> Reader<'a> {
    fn need(&self, off: usize, n: usize, what: &'static str) -> Result<()> {
        let abs = self.base.checked_add(off).ok_or(MachoError::Truncated {
            offset: off,
            need: n,
            len: self.data.len(),
            what,
        })?;
        if abs.checked_add(n).map_or(true, |end| end > self.data.len()) {
            return Err(MachoError::Truncated {
                offset: abs,
                need: n,
                len: self.data.len(),
                what,
            });
        }
        Ok(())
    }
    fn u8_at(&self, off: usize) -> u8 {
        self.data[self.base + off]
    }
    fn u32le(&self, off: usize) -> u32 {
        u32::from_le_bytes(
            self.data[self.base + off..self.base + off + 4]
                .try_into()
                .unwrap(),
        )
    }
    fn u32be(&self, off: usize) -> u32 {
        u32::from_be_bytes(
            self.data[self.base + off..self.base + off + 4]
                .try_into()
                .unwrap(),
        )
    }
    fn u64le(&self, off: usize) -> u64 {
        u64::from_le_bytes(
            self.data[self.base + off..self.base + off + 8]
                .try_into()
                .unwrap(),
        )
    }
    fn cstr(&self, off: usize) -> Result<String> {
        let start = self.base + off;
        if start >= self.data.len() {
            return Err(MachoError::StringOutOfBounds { offset: off });
        }
        let mut end = start;
        while end < self.data.len() && self.data[end] != 0 {
            end += 1;
        }
        Ok(String::from_utf8_lossy(&self.data[start..end]).into_owned())
    }
    fn fixed_name(&self, off: usize) -> String {
        let mut end = off;
        while end < off + 16
            && end < self.data.len().saturating_sub(self.base)
            && self.data[self.base + end] != 0
        {
            end += 1;
        }
        String::from_utf8_lossy(&self.data[self.base + off..self.base + end]).into_owned()
    }
    fn uleb(&self, mut off: usize) -> Result<(u64, usize)> {
        let start = off;
        let mut result: u64 = 0;
        let mut shift = 0;
        loop {
            if self.base + off >= self.data.len() {
                return Err(MachoError::InvalidUleb {
                    offset: self.base + off,
                });
            }
            let byte = self.data[self.base + off];
            off += 1;
            if shift < 64 {
                result |= ((byte & 0x7f) as u64) << shift;
            }
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift >= 70 {
                return Err(MachoError::InvalidUleb {
                    offset: self.base + start,
                });
            }
        }
        Ok((result, off))
    }
    fn sleb(&self, start: usize) -> Result<(i64, usize)> {
        let (value, next) = self.uleb_raw(start)?;
        Ok((value, next))
    }
    fn uleb_raw(&self, mut off: usize) -> Result<(i64, usize)> {
        let start = off;
        let mut result: i64 = 0;
        let mut shift = 0;
        let mut byte: u8;
        loop {
            if self.base + off >= self.data.len() {
                return Err(MachoError::InvalidUleb {
                    offset: self.base + off,
                });
            }
            byte = self.data[self.base + off];
            off += 1;
            if shift < 64 {
                result |= (((byte & 0x7f) as i64) << shift) as i64;
            }
            shift += 7;
            if byte & 0x80 == 0 {
                break;
            }
            if shift >= 70 {
                return Err(MachoError::InvalidUleb {
                    offset: self.base + start,
                });
            }
        }
        if shift < 64 && (byte & 0x40) != 0 {
            result |= -1i64 << shift;
        }
        Ok((result, off))
    }
}

#[derive(Default)]
struct DyldInfoRanges {
    bind: (usize, usize),
    weak_bind: (usize, usize),
    lazy_bind: (usize, usize),
}
#[derive(Default)]
struct Symtab {
    symoff: usize,
    nsyms: usize,
    stroff: usize,
    strsize: usize,
}
#[derive(Default)]
struct Dysymtab {
    indirectsymoff: usize,
    nindirectsyms: usize,
}

/// Parse a thin 64-bit Mach-O or a fat binary (selecting the arm64 slice).
pub fn parse(data: &[u8]) -> Result<MachO> {
    if data.len() < 8 {
        return Err(MachoError::TooSmall { len: data.len() });
    }
    let magic_be = u32::from_be_bytes(data[0..4].try_into().unwrap());
    let magic_le = u32::from_le_bytes(data[0..4].try_into().unwrap());
    if magic_be == FAT_MAGIC || magic_le == FAT_CIGAM {
        parse_fat(data)
    } else {
        parse_thin(data, 0, false)
    }
}

fn parse_fat(data: &[u8]) -> Result<MachO> {
    let r = Reader { data, base: 0 };
    let magic = r.u32be(0);
    if magic != FAT_MAGIC {
        return Err(MachoError::FatBadMagic { magic });
    }
    let narches = r.u32be(4) as usize;
    let mut arches = Vec::new();
    let mut arm64: Option<(usize, usize)> = None; // (offset, size)
    for i in 0..narches {
        let off = 8 + i * 20;
        r.need(off, 20, "fat_arch")?;
        let cputype = r.u32be(off);
        let _sub = r.u32be(off + 4);
        let offset = r.u32be(off + 8) as usize;
        let size = r.u32be(off + 12) as usize;
        arches.push(cputype);
        // Prefer full arm64; arm64e (0x0100000C subtype 2) is reported but
        // phase 1 selects plain arm64 slices only.
        if cputype == CPU_TYPE_ARM64 && arm64.is_none() {
            arm64 = Some((offset, size));
        }
    }
    let (offset, _size) = arm64.ok_or(MachoError::NoArm64Slice { arches })?;
    if offset >= data.len() {
        return Err(MachoError::Truncated {
            offset,
            need: 32,
            len: data.len(),
            what: "fat slice",
        });
    }
    parse_thin(data, offset, true)
}

fn parse_thin(data: &[u8], base: usize, is_fat: bool) -> Result<MachO> {
    let r = Reader { data, base };
    r.need(0, 32, "mach_header_64")?;
    let magic = r.u32le(0);
    if magic != MH_MAGIC_64 {
        return Err(MachoError::BadMagic { magic });
    }
    let cpu_type = r.u32le(4);
    let cpu_subtype = r.u32le(8);
    let file_type = r.u32le(12);
    let ncmds = r.u32le(16) as usize;
    let sizeofcmds = r.u32le(20) as usize;
    if cpu_type != CPU_TYPE_ARM64 {
        return Err(MachoError::UnsupportedArch { cpu_type });
    }
    r.need(32, sizeofcmds, "load commands")?;

    let mut segments: Vec<Segment> = Vec::new();
    let mut sections: Vec<Section> = Vec::new();
    let mut libraries: Vec<String> = Vec::new();
    let mut function_metadata_commands_ok = true;
    let mut entry_point: Option<u64> = None;
    let mut platform = None;
    let mut encryption: Option<EncryptionInfo> = None;
    let mut has_chained_fixups = false;
    let mut chained_fixups_range: Option<(usize, usize)> = None;
    let mut dyld: Option<DyldInfoRanges> = None;
    let mut dyld_command_count = 0usize;
    let mut symtab = Symtab::default();
    let mut symtab_command_count = 0usize;
    let mut dysymtab = Dysymtab::default();
    let mut dysymtab_command_count = 0usize;
    let mut have_dysymtab = false;

    let mut cursor = 32usize;
    for idx in 0..ncmds {
        r.need(cursor, 8, "load command header")?;
        let cmd = r.u32le(cursor);
        let cmdsize = r.u32le(cursor + 4) as usize;
        if cmdsize < 8 || cursor + cmdsize > 32 + sizeofcmds {
            return Err(MachoError::BadLoadCommand {
                index: idx,
                cmd,
                cmdsize: cmdsize as u32,
            });
        }
        // Some alternate dylib commands aren't represented in this parser's
        // ordinal list. Even an earlier unmodeled dependency would change
        // the owner of the ordinal. Deny only optional certification here.
        let alternate = matches!(
            cmd & 0x7fff_ffff,
            0x6 | 0x7 | 0xd | 0x10 | 0x18 | 0x1f | 0x20 | 0x23 | 0x27
        );
        let unmodeled_required = cmd & 0x8000_0000 != 0
            && !matches!(
                cmd,
                LC_DYLD_INFO_ONLY | LC_MAIN | LC_DYLD_EXPORTS_TRIE | 0x8000_001c
            );
        function_metadata_commands_ok &= !alternate && !unmodeled_required;
        match cmd {
            LC_SEGMENT_64 => {
                if cmdsize < 72 {
                    return Err(MachoError::BadLoadCommand {
                        index: idx,
                        cmd,
                        cmdsize: cmdsize as u32,
                    });
                }
                r.need(cursor, 72, "segment_command_64")?;
                let seg = Segment {
                    name: r.fixed_name(cursor + 8),
                    vmaddr: r.u64le(cursor + 24),
                    vmsize: r.u64le(cursor + 32),
                    fileoff: r.u64le(cursor + 40),
                    filesize: r.u64le(cursor + 48),
                    maxprot: r.u32le(cursor + 56),
                    initprot: r.u32le(cursor + 60),
                };
                let nsects = r.u32le(cursor + 64) as usize;
                segments.push(seg.clone());
                for s in 0..nsects {
                    let soff = cursor + 72 + s * 80;
                    r.need(soff, 80, "section_64")?;
                    sections.push(Section {
                        name: r.fixed_name(soff),
                        segname: r.fixed_name(soff + 16),
                        addr: r.u64le(soff + 32),
                        size: r.u64le(soff + 40),
                        offset: r.u32le(soff + 48),
                        align: r.u32le(soff + 52),
                        flags: r.u32le(soff + 64),
                        reserved1: r.u32le(soff + 68),
                        reserved2: r.u32le(soff + 72),
                    });
                }
            }
            LC_MAIN => {
                r.need(cursor, 24, "entry_point_command")?;
                let entryoff = r.u64le(cursor + 8);
                // Preferred __TEXT vmaddr + entryoff (standard for PIE arm64).
                let text_base = segments
                    .iter()
                    .find(|s| s.name == "__TEXT")
                    .map(|s| s.vmaddr)
                    .unwrap_or(0);
                entry_point = Some(text_base.wrapping_add(entryoff));
            }
            LC_UNIXTHREAD | LC_THREAD => {
                r.need(cursor, 16, "thread_command")?;
                let count = r.u32le(cursor + 12) as usize;
                // arm64 thread state: x0..x28, fp, lr, sp, pc (33 u64 = 66 u32).
                if count >= 66 {
                    r.need(cursor + 16 + 32 * 8, 8, "arm64 thread pc")?;
                    let pc = r.u64le(cursor + 16 + 32 * 8);
                    if pc != 0 {
                        entry_point = Some(pc);
                    }
                }
            }
            LC_LOAD_DYLIB | LC_ID_DYLIB | LC_LOAD_WEAK_DYLIB | LC_REEXPORT_DYLIB
            | LC_LOAD_UPWARD_DYLIB => {
                if cmdsize >= 24 {
                    r.need(cursor, 24, "dylib_command")?;
                    let name_off = r.u32le(cursor + 8) as usize;
                    // name offset is relative to the load command start.
                    let lib_name = r.cstr(cursor + name_off)?;
                    if cmd != LC_ID_DYLIB {
                        function_metadata_commands_ok &= cmd == LC_LOAD_DYLIB
                            && name_off >= 24
                            && name_off
                                .checked_add(lib_name.len())
                                .is_some_and(|end| end < cmdsize);
                        libraries.push(lib_name);
                    }
                } else {
                    function_metadata_commands_ok = false;
                }
            }
            LC_SYMTAB => {
                symtab_command_count += 1;
                function_metadata_commands_ok &= cmdsize >= 24;
                r.need(cursor, 24, "symtab_command")?;
                symtab = Symtab {
                    symoff: r.u32le(cursor + 8) as usize,
                    nsyms: r.u32le(cursor + 12) as usize,
                    stroff: r.u32le(cursor + 16) as usize,
                    strsize: r.u32le(cursor + 20) as usize,
                };
            }
            LC_DYSYMTAB => {
                dysymtab_command_count += 1;
                function_metadata_commands_ok &= cmdsize >= 80;
                r.need(cursor, 80, "dysymtab_command")?;
                // After cmd/cmdsize: ilocalsym is field 0. indirectsymoff is
                // field 12 (offset 8 + 12*4), nindirectsyms field 13.
                dysymtab = Dysymtab {
                    indirectsymoff: r.u32le(cursor + 8 + 12 * 4) as usize,
                    nindirectsyms: r.u32le(cursor + 8 + 13 * 4) as usize,
                };
                have_dysymtab = true;
            }
            LC_DYLD_INFO | LC_DYLD_INFO_ONLY => {
                dyld_command_count += 1;
                function_metadata_commands_ok &= cmdsize >= 48;
                r.need(cursor, 48, "dyld_info_command")?;
                let get = |field: usize| r.u32le(cursor + field) as usize;
                dyld = Some(DyldInfoRanges {
                    bind: (get(16), get(20)),
                    weak_bind: (get(24), get(28)),
                    lazy_bind: (get(32), get(36)),
                });
            }
            // LC_BUILD_VERSION and legacy LC_VERSION_MIN_IPHONEOS.
            0x32 | 0x25 => {
                if cmdsize < if cmd == 0x32 { 24 } else { 16 } || platform.is_some() {
                    return Err(MachoError::BadLoadCommand {
                        index: idx,
                        cmd,
                        cmdsize: cmdsize as u32,
                    });
                }
                platform = Some(if cmd == 0x25 { 2 } else { r.u32le(cursor + 8) });
            }
            LC_ENCRYPTION_INFO_64 | 0x21 => {
                if cmdsize < if cmd == 0x21 { 20 } else { 24 } || encryption.is_some() {
                    return Err(MachoError::BadLoadCommand {
                        index: idx,
                        cmd,
                        cmdsize: cmdsize as u32,
                    });
                }
                encryption = Some(EncryptionInfo {
                    cryptoff: r.u32le(cursor + 8),
                    cryptsize: r.u32le(cursor + 12),
                    cryptid: r.u32le(cursor + 16),
                });
            }
            LC_DYLD_CHAINED_FIXUPS => {
                r.need(cursor, 16, "linkedit_data_command (chained fixups)")?;
                has_chained_fixups = true;
                let dataoff = r.u32le(cursor + 8) as usize;
                let datasize = r.u32le(cursor + 12) as usize;
                chained_fixups_range = Some((dataoff, datasize));
            }
            LC_DYLD_EXPORTS_TRIE => {}
            _ => {}
        }
        cursor += cmdsize;
    }

    if let Some(enc) = &encryption {
        if enc.cryptid != 0 {
            return Err(MachoError::Encrypted {
                cryptid: enc.cryptid,
                cryptoff: enc.cryptoff,
                cryptsize: enc.cryptsize,
            });
        }
    }

    // ---- Symbols (nlist_64: n_strx u32, n_type u8, n_sect u8, n_desc u16, n_value u64) ----
    let mut symbols: Vec<Symbol> = Vec::new();
    let mut raw_nlist = Vec::new();
    if symtab.nsyms > 0 && symtab.symoff > 0 {
        for i in 0..symtab.nsyms {
            let soff = symtab.symoff + i * 16;
            r.need(soff, 16, "symbol table entry")?;
            let n_strx = r.u32le(soff) as usize;
            let n_type = r.u8_at(soff + 4);
            let n_sect = r.u8_at(soff + 5);
            let n_desc = (r.u32le(soff + 4) >> 16) as u16;
            raw_nlist.push((n_type, n_desc));
            let n_value = r.u64le(soff + 8);
            let name = if n_strx == 0 {
                String::new()
            } else if n_strx < symtab.strsize {
                r.cstr(symtab.stroff + n_strx)?
            } else {
                String::new()
            };
            let is_undefined = (n_type & 0x0E) == 0x00;
            let is_external = (n_type & 0x01) != 0;
            symbols.push(Symbol {
                name,
                value: n_value,
                section_ordinal: n_sect,
                is_undefined,
                is_external,
            });
        }
    }

    // ---- Indirect symbol table (for stub pointer sections) ----
    let indirect: Vec<u32> = if have_dysymtab && dysymtab.nindirectsyms > 0 {
        let mut v = Vec::with_capacity(dysymtab.nindirectsyms);
        for i in 0..dysymtab.nindirectsyms {
            let off = dysymtab.indirectsymoff + i * 4;
            r.need(off, 4, "indirect symbol table")?;
            v.push(r.u32le(off));
        }
        v
    } else {
        Vec::new()
    };

    let mut imports: Vec<Import> = Vec::new();
    let mut rebases: Vec<Rebase> = Vec::new();

    // Dyld chained fixups (modern iOS / macOS arm64 binaries).
    if let Some((off, size)) = chained_fixups_range {
        if size > 0 {
            decode_chained_fixups(&r, off, size, &segments, &mut imports, &mut rebases)?;
        }
    }

    // Dyld bind / lazy / weak opcodes.
    let mut complete_eager_bindings = false;
    if let Some(info) = &dyld {
        for (range, kind) in [
            (info.bind, ImportKind::Bind),
            (info.weak_bind, ImportKind::WeakBind),
            (info.lazy_bind, ImportKind::LazyBind),
        ] {
            if range.1 > 0 {
                let complete =
                    decode_bind_stream(&r, range.0, range.1, kind, &segments, &mut imports)?;
                if kind == ImportKind::Bind {
                    complete_eager_bindings =
                        complete && info.weak_bind.1 == 0 && info.lazy_bind.1 == 0;
                }
            }
        }
    }

    // Indirect entries for __got / __la_symbol_ptr / __stubs sections.
    const S_NON_LAZY_SYMBOL_POINTERS: u32 = 0x6;
    const S_LAZY_SYMBOL_POINTERS: u32 = 0x7;
    const S_SYMBOL_STUBS: u32 = 0x8;
    for sec in &sections {
        let ty = sec.flags & 0xFF;
        if ty == S_NON_LAZY_SYMBOL_POINTERS || ty == S_LAZY_SYMBOL_POINTERS {
            let start = sec.reserved1 as usize;
            let count = (sec.size / 8) as usize;
            for i in 0..count {
                if let Some(&sym_idx) = indirect.get(start + i) {
                    if let Some(sym) = symbols.get(sym_idx as usize) {
                        if !sym.name.is_empty() {
                            imports.push(Import {
                                name: sym.name.clone(),
                                library_ordinal: 0,
                                kind: ImportKind::Indirect,
                                slot_vmaddr: Some(sec.addr + (i as u64) * 8),
                                addend: 0,
                            });
                        }
                    }
                }
            }
        } else if ty == S_SYMBOL_STUBS {
            let start = sec.reserved1 as usize;
            let stub_size = if sec.reserved2 == 0 {
                12
            } else {
                sec.reserved2 as u64
            };
            let count = if stub_size == 0 {
                0
            } else {
                (sec.size / stub_size) as usize
            };
            for i in 0..count {
                if let Some(&sym_idx) = indirect.get(start + i) {
                    if let Some(sym) = symbols.get(sym_idx as usize) {
                        if !sym.name.is_empty() {
                            imports.push(Import {
                                name: sym.name.clone(),
                                library_ordinal: 0,
                                kind: ImportKind::Indirect,
                                slot_vmaddr: None,
                                addend: 0,
                            });
                        }
                    }
                }
            }
        }
    }

    // Remaining undefined symbols (imports without a known slot).
    for sym in &symbols {
        if sym.is_undefined && !sym.name.is_empty() {
            imports.push(Import {
                name: sym.name.clone(),
                library_ordinal: 0,
                kind: ImportKind::UndefinedSymbol,
                slot_vmaddr: None,
                addend: 0,
            });
        }
    }

    let arch_name = if is_fat {
        "arm64 (fat slice)".to_string()
    } else {
        "arm64".to_string()
    };
    let _ = BTreeMap::<u32, u32>::new(); // (keeps std imports minimal / future use)

    // The existing import list remains unchanged. This optional evidence
    // can't enable anything on flattened namespaces or incompletely modeled
    // lazy, weak and chained binding formats.
    let flags = r.u32le(24);
    let eager_functions = if file_type == 2
        && flags & 0x180 == 0x80
        && !has_chained_fixups
        && function_metadata_commands_ok
        && dyld_command_count == 1
        && symtab_command_count == 1
        && dysymtab_command_count == 1
        && complete_eager_bindings
    {
        eager_function::candidates(
            &r, &sections, &segments, &indirect, &symbols, &raw_nlist, &libraries,
        )
    } else {
        BTreeMap::new()
    };

    Ok(MachO {
        arch_name,
        cpu_type,
        cpu_subtype,
        file_type,
        is_fat,
        thin_offset: base,
        segments,
        sections,
        libraries,
        imports,
        rebases,
        symbols,
        entry_point,
        encryption,
        has_chained_fixups,
        has_dyld_info: dyld.is_some(),
        platform,
        load_command_count: ncmds,
        eager_functions,
    })
}

/// Decode `LC_DYLD_CHAINED_FIXUPS` (public dyld chained-fixups format).
/// Walks segment pointer chains to collect both external binds (with exact
/// slot VM address, library ordinal, and addend) and internal rebases.
fn decode_chained_fixups(
    r: &Reader<'_>,
    base_off: usize,
    size: usize,
    segments: &[Segment],
    imports_out: &mut Vec<Import>,
    rebases_out: &mut Vec<Rebase>,
) -> Result<()> {
    if size < 28 {
        return Ok(());
    }
    r.need(base_off, 28, "dyld_chained_fixups_header")?;
    let starts_offset = r.u32le(base_off + 4) as usize;
    let imports_offset = r.u32le(base_off + 8) as usize;
    let symbols_offset = r.u32le(base_off + 12) as usize;
    let imports_count = r.u32le(base_off + 16) as usize;
    let imports_format = r.u32le(base_off + 20);

    // Decode import table: (name, lib_ordinal, addend, is_weak).
    let mut table: Vec<(String, i64, i64, bool)> = Vec::with_capacity(imports_count);
    for i in 0..imports_count {
        match imports_format {
            1 => {
                // DYLD_CHAINED_IMPORT (4 bytes)
                let off = base_off + imports_offset + i * 4;
                r.need(off, 4, "dyld_chained_import")?;
                let w = r.u32le(off);
                let lib_ord = (w & 0xFF) as i8 as i64;
                let weak = ((w >> 8) & 1) != 0;
                let name_off = (w >> 9) as usize;
                let name = r.cstr(base_off + symbols_offset + name_off)?;
                table.push((name, lib_ord, 0, weak));
            }
            2 => {
                // DYLD_CHAINED_IMPORT_ADDEND (8 bytes)
                let off = base_off + imports_offset + i * 8;
                r.need(off, 8, "dyld_chained_import_addend")?;
                let w = r.u32le(off);
                let addend = r.u32le(off + 4) as i32 as i64;
                let lib_ord = (w & 0xFF) as i8 as i64;
                let weak = ((w >> 8) & 1) != 0;
                let name_off = (w >> 9) as usize;
                let name = r.cstr(base_off + symbols_offset + name_off)?;
                table.push((name, lib_ord, addend, weak));
            }
            3 => {
                // DYLD_CHAINED_IMPORT_ADDEND64 (16 bytes)
                let off = base_off + imports_offset + i * 16;
                r.need(off, 16, "dyld_chained_import_addend64")?;
                let w = r.u64le(off);
                let addend = r.u64le(off + 8) as i64;
                let lib_ord = (w & 0xFFFF) as i16 as i64;
                let weak = ((w >> 16) & 1) != 0;
                let name_off = ((w >> 32) & 0xFFFF_FFFF) as usize;
                let name = r.cstr(base_off + symbols_offset + name_off)?;
                table.push((name, lib_ord, addend, weak));
            }
            _ => return Ok(()),
        }
    }

    if starts_offset == 0 {
        return Ok(());
    }
    let starts_abs = base_off + starts_offset;
    r.need(starts_abs, 4, "dyld_chained_starts_in_image")?;
    let seg_count = r.u32le(starts_abs) as usize;
    r.need(starts_abs + 4, seg_count * 4, "seg_info_offset[]")?;

    let image_base = segments
        .iter()
        .find(|s| s.name == "__TEXT")
        .map(|s| s.vmaddr)
        .unwrap_or(0);

    for seg_idx in 0..seg_count {
        let seg_info_rel = r.u32le(starts_abs + 4 + seg_idx * 4) as usize;
        if seg_info_rel == 0 {
            continue;
        }
        let Some(seg) = segments.get(seg_idx) else {
            continue;
        };
        let seg_info = starts_abs + seg_info_rel;
        r.need(seg_info, 24, "dyld_chained_starts_in_segment")?;
        let page_size = u16::from_le_bytes([r.u8_at(seg_info + 4), r.u8_at(seg_info + 5)]) as usize;
        let ptr_fmt = u16::from_le_bytes([r.u8_at(seg_info + 6), r.u8_at(seg_info + 7)]);
        let seg_offset = r.u64le(seg_info + 8);
        let page_count =
            u16::from_le_bytes([r.u8_at(seg_info + 20), r.u8_at(seg_info + 21)]) as usize;
        r.need(seg_info + 22, page_count * 2, "page_start[]")?;

        let stride: usize = match ptr_fmt {
            2 | 6 => 4,      // PTR_64, PTR_64_OFFSET
            1 | 9 | 12 => 8, // ARM64E variants
            _ => continue,
        };

        for page_idx in 0..page_count {
            let page_start = u16::from_le_bytes([
                r.u8_at(seg_info + 22 + page_idx * 2),
                r.u8_at(seg_info + 23 + page_idx * 2),
            ]);
            if page_start == 0xFFFF || (page_start & 0x8000) != 0 {
                continue;
            }
            let mut offset_in_page = page_start as usize;
            let page_fileoff = seg_offset as usize + page_idx * page_size;
            let page_vmaddr = seg.vmaddr.wrapping_add((page_idx * page_size) as u64);

            for _ in 0..4096 {
                let slot_fileoff = page_fileoff + offset_in_page;
                let slot_vmaddr = page_vmaddr.wrapping_add(offset_in_page as u64);
                if r.base + slot_fileoff + 8 > r.data.len() {
                    break;
                }
                let raw = r.u64le(slot_fileoff);
                let is_bind = (raw >> 63) & 1 == 1;
                let next = ((raw >> 51) & 0xFFF) as usize;

                if is_bind {
                    let (ord, addend) = match ptr_fmt {
                        2 | 6 => {
                            let ord = (raw & 0xFF_FFFF) as usize;
                            let add = ((raw >> 24) & 0xFF) as i64;
                            (ord, add)
                        }
                        12 => {
                            // ARM64E_USERLAND24
                            let ord = (raw & 0xFF_FFFF) as usize;
                            let add = (((raw >> 32) & 0x7_FFFF) as i64) << 45 >> 45;
                            (ord, add)
                        }
                        _ => {
                            // ARM64E / USERLAND
                            let ord = (raw & 0xFFFF) as usize;
                            let add = (((raw >> 32) & 0x7_FFFF) as i64) << 45 >> 45;
                            (ord, add)
                        }
                    };
                    if let Some((name, lib_ord, tbl_add, weak)) = table.get(ord) {
                        imports_out.push(Import {
                            name: name.clone(),
                            library_ordinal: *lib_ord,
                            kind: if *weak {
                                ImportKind::WeakBind
                            } else {
                                ImportKind::Bind
                            },
                            slot_vmaddr: Some(slot_vmaddr),
                            addend: tbl_add.saturating_add(addend),
                        });
                    }
                } else {
                    // Rebase
                    let target = match ptr_fmt {
                        2 => raw & 0xF_FFFF_FFFF,                          // PTR_64: raw vmaddr
                        6 => image_base.wrapping_add(raw & 0xF_FFFF_FFFF), // PTR_64_OFFSET
                        _ => {
                            // ARM64E variants: low 43 bits = offset/target
                            let t = raw & 0x7FF_FFFF_FFFF;
                            if ptr_fmt == 9 || ptr_fmt == 12 {
                                image_base.wrapping_add(t)
                            } else {
                                t
                            }
                        }
                    };
                    rebases_out.push(Rebase {
                        slot_vmaddr,
                        target_vmaddr: target,
                    });
                }

                if next == 0 {
                    break;
                }
                offset_in_page += next * stride;
                if offset_in_page >= page_size {
                    break;
                }
            }
        }
    }
    Ok(())
}

fn decode_bind_stream(
    r: &Reader<'_>,
    off: usize,
    size: usize,
    kind: ImportKind,
    segments: &[Segment],
    out: &mut Vec<Import>,
) -> Result<bool> {
    let mut certifiable = true;
    let mut pc = off;
    let end = off.saturating_add(size);
    let mut seg_index: usize = 0;
    let mut seg_offset: u64 = 0;
    let mut library_ordinal: i64 = 0;
    let mut symbol_name = String::new();
    let mut addend: i64 = 0;

    let slot_addr = |segments: &[Segment], seg_index: usize, seg_offset: u64| -> Option<u64> {
        segments
            .get(seg_index)
            .map(|s| s.vmaddr.wrapping_add(seg_offset))
    };

    while pc < end {
        if r.base + pc >= r.data.len() {
            return Err(MachoError::Truncated {
                offset: r.base + pc,
                need: 1,
                len: r.data.len(),
                what: "bind stream",
            });
        }
        let byte = r.data[r.base + pc];
        let opcode = byte & 0xF0;
        let imm = (byte & 0x0F) as i64;
        pc += 1;
        match opcode {
            0x00 => {
                // Leave binding unchanged; only certify a fully consumed
                // single stream with a well-formed terminator and zero padding.
                let trailing = r
                    .base
                    .checked_add(pc)
                    .zip(r.base.checked_add(end))
                    .and_then(|(start, end)| r.data.get(start..end));
                return Ok(certifiable
                    && byte == 0
                    && trailing.is_some_and(|tail| tail.iter().all(|&b| b == 0)));
            }
            0x10 => library_ordinal = imm, // SET_DYLIB_ORDINAL_IMM
            0x20 => {
                let (v, next) = r.uleb(pc)?;
                library_ordinal = v as i64;
                pc = next;
            }
            0x30 => library_ordinal = imm - 16, // SET_DYLIB_SPECIAL_IMM (sign-extended low nibble)
            0x40 => {
                // SET_SYMBOL_TRAILING_FLAGS_IMM: flags in imm, cstring follows.
                certifiable &= imm == 0;
                symbol_name = r.cstr(pc)?;
                pc += symbol_name.len() + 1;
            }
            0x50 => {
                certifiable &= imm == 1;
            } // SET_TYPE_IMM: pointer only
            0x60 => {
                let (v, next) = r.sleb(pc)?;
                addend = v;
                pc = next;
            }
            0x70 => {
                seg_index = imm as usize;
                let (v, next) = r.uleb(pc)?;
                seg_offset = v;
                pc = next;
            }
            0x80 => {
                let (v, next) = r.uleb(pc)?;
                certifiable &= seg_offset.checked_add(v).is_some();
                seg_offset = seg_offset.wrapping_add(v);
                pc = next;
            }
            0x90 => {
                // DO_BIND
                certifiable &= segments.get(seg_index).is_some_and(|s| {
                    seg_offset.checked_add(8).is_some_and(|end| end <= s.vmsize)
                        && s.vmaddr
                            .checked_add(seg_offset)
                            .and_then(|at| at.checked_add(8))
                            .is_some()
                });
                out.push(Import {
                    name: symbol_name.clone(),
                    library_ordinal,
                    kind,
                    slot_vmaddr: slot_addr(segments, seg_index, seg_offset),
                    addend,
                });
                seg_offset = seg_offset.wrapping_add(8);
            }
            0xA0 => {
                certifiable = false;
                out.push(Import {
                    name: symbol_name.clone(),
                    library_ordinal,
                    kind,
                    slot_vmaddr: slot_addr(segments, seg_index, seg_offset),
                    addend,
                });
                let (v, next) = r.uleb(pc)?;
                seg_offset = seg_offset.wrapping_add(v).wrapping_add(8);
                pc = next;
            }
            0xB0 => {
                certifiable = false;
                out.push(Import {
                    name: symbol_name.clone(),
                    library_ordinal,
                    kind,
                    slot_vmaddr: slot_addr(segments, seg_index, seg_offset),
                    addend,
                });
                seg_offset = seg_offset.wrapping_add((imm as u64) * 8).wrapping_add(8);
            }
            0xC0 => {
                certifiable = false;
                let (count, next) = r.uleb(pc)?;
                let (skip, next2) = r.uleb(next)?;
                pc = next2;
                for _ in 0..count {
                    out.push(Import {
                        name: symbol_name.clone(),
                        library_ordinal,
                        kind,
                        slot_vmaddr: slot_addr(segments, seg_index, seg_offset),
                        addend,
                    });
                    seg_offset = seg_offset.wrapping_add(skip).wrapping_add(8);
                }
            }
            _ => {
                return Err(MachoError::UnsupportedBindOpcode {
                    offset: r.base + pc - 1,
                    opcode: byte,
                });
            }
        }
        if pc > end {
            break;
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth(encrypted: bool, fat_wrap: bool) -> Vec<u8> {
        // Minimal thin Mach-O: __PAGEZERO + __TEXT (1 section), LC_MAIN,
        // LC_ENCRYPTION_INFO_64, LC_SYMTAB with one undefined import "_write".
        let text_fileoff: usize = 0x4000;
        let mut cmds: Vec<u8> = Vec::new();
        let mut push_seg = |name: &str,
                            vmaddr: u64,
                            vmsize: u64,
                            fileoff: u64,
                            filesize: u64,
                            nsects: u32,
                            extra: &[u8]| {
            let mut c = Vec::new();
            c.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
            c.extend_from_slice(&((72 + nsects as usize * 80) as u32).to_le_bytes());
            let mut nm = [0u8; 16];
            nm[..name.len()].copy_from_slice(name.as_bytes());
            c.extend_from_slice(&nm);
            c.extend_from_slice(&vmaddr.to_le_bytes());
            c.extend_from_slice(&vmsize.to_le_bytes());
            c.extend_from_slice(&fileoff.to_le_bytes());
            c.extend_from_slice(&filesize.to_le_bytes());
            c.extend_from_slice(&7u32.to_le_bytes()); // maxprot
            c.extend_from_slice(&5u32.to_le_bytes()); // initprot
            c.extend_from_slice(&nsects.to_le_bytes());
            c.extend_from_slice(&0u32.to_le_bytes());
            c.extend_from_slice(extra);
            cmds.extend_from_slice(&c);
        };
        push_seg("__PAGEZERO", 0, 0x1_0000_0000, 0, 0, 0, &[]);
        let mut sect = Vec::new();
        let mut nm = [0u8; 16];
        nm[..6].copy_from_slice(b"__text");
        sect.extend_from_slice(&nm);
        let mut sm = [0u8; 16];
        sm[..6].copy_from_slice(b"__TEXT");
        sect.extend_from_slice(&sm);
        sect.extend_from_slice(&0x1000_4000u64.to_le_bytes()); // addr
        sect.extend_from_slice(&16u64.to_le_bytes()); // size
        sect.extend_from_slice(&(text_fileoff as u32).to_le_bytes()); // offset
        sect.extend_from_slice(&0u32.to_le_bytes()); // align
        sect.extend_from_slice(&0u32.to_le_bytes()); // reloff
        sect.extend_from_slice(&0u32.to_le_bytes()); // nreloc
        sect.extend_from_slice(&0x8000_0004u32.to_le_bytes()); // flags
        sect.extend_from_slice(&0u32.to_le_bytes());
        sect.extend_from_slice(&0u32.to_le_bytes());
        sect.extend_from_slice(&0u32.to_le_bytes());
        push_seg("__TEXT", 0x1_0000_0000, 0x8000, 0, 0x8000, 1, &sect);
        // LC_MAIN
        let mut m = Vec::new();
        m.extend_from_slice(&LC_MAIN.to_le_bytes());
        m.extend_from_slice(&24u32.to_le_bytes());
        m.extend_from_slice(&(text_fileoff as u64).to_le_bytes());
        m.extend_from_slice(&0u64.to_le_bytes());
        cmds.extend_from_slice(&m);
        // LC_ENCRYPTION_INFO_64
        let mut e = Vec::new();
        e.extend_from_slice(&LC_ENCRYPTION_INFO_64.to_le_bytes());
        e.extend_from_slice(&24u32.to_le_bytes());
        e.extend_from_slice(&(text_fileoff as u32).to_le_bytes());
        e.extend_from_slice(&16u32.to_le_bytes());
        e.extend_from_slice(&(if encrypted { 1u32 } else { 0u32 }).to_le_bytes());
        e.extend_from_slice(&0u32.to_le_bytes());
        cmds.extend_from_slice(&e);
        // LC_SYMTAB: symoff/str computed after we know header+cmds size; fill later.
        let header_size = 32 + cmds.len() + 24;
        let symoff = header_size;
        let stroff = symoff + 32; // 2 entries * 16
        let mut s = Vec::new();
        s.extend_from_slice(&LC_SYMTAB.to_le_bytes());
        s.extend_from_slice(&24u32.to_le_bytes());
        s.extend_from_slice(&(symoff as u32).to_le_bytes());
        s.extend_from_slice(&2u32.to_le_bytes());
        s.extend_from_slice(&(stroff as u32).to_le_bytes());
        s.extend_from_slice(&16u32.to_le_bytes());
        cmds.extend_from_slice(&s);

        let mut thin = Vec::new();
        thin.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
        thin.extend_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
        thin.extend_from_slice(&0u32.to_le_bytes());
        thin.extend_from_slice(&2u32.to_le_bytes()); // EXECUTE
        thin.extend_from_slice(&5u32.to_le_bytes());
        thin.extend_from_slice(&(cmds.len() as u32).to_le_bytes());
        thin.extend_from_slice(&0u32.to_le_bytes());
        thin.extend_from_slice(&0u32.to_le_bytes());
        thin.extend_from_slice(&cmds);
        assert_eq!(thin.len(), symoff);
        // symbol 0: _main defined; symbol 1: _write undefined external (n_type 0x01)
        let sym = |strx: u32, ty: u8, sectv: u8, val: u64| {
            let mut b = Vec::new();
            b.extend_from_slice(&strx.to_le_bytes());
            b.push(ty);
            b.push(sectv);
            b.extend_from_slice(&0u16.to_le_bytes());
            b.extend_from_slice(&val.to_le_bytes());
            b
        };
        thin.extend_from_slice(&sym(1, 0x0F, 1, 0x1000_4000)); // \0_main
        thin.extend_from_slice(&sym(7, 0x01, 0, 0)); // _write
        thin.extend_from_slice(b"\0_main\0_write\0\0\0");
        thin.resize(symoff + 96, 0);
        if !fat_wrap {
            return thin;
        }
        let mut fat = Vec::new();
        fat.extend_from_slice(&FAT_MAGIC.to_be_bytes());
        fat.extend_from_slice(&1u32.to_be_bytes());
        fat.extend_from_slice(&CPU_TYPE_ARM64.to_be_bytes());
        fat.extend_from_slice(&0u32.to_be_bytes());
        fat.extend_from_slice(&48u32.to_be_bytes()); // offset
        fat.extend_from_slice(&(thin.len() as u32).to_be_bytes());
        fat.extend_from_slice(&0u32.to_be_bytes());
        while fat.len() < 48 {
            fat.push(0);
        }
        fat.extend_from_slice(&thin);
        fat
    }

    #[test]
    fn parses_synthetic_thin_and_fat() {
        let m = parse(&synth(false, false)).unwrap();
        assert_eq!(m.cpu_type, CPU_TYPE_ARM64);
        assert_eq!(m.entry_point, Some(0x1_0000_0000 + 0x4000));
        assert!(m.import_names().contains(&"_write"), "{:?}", m.imports);
        assert_eq!(m.sections.len(), 1);
        let f = parse(&synth(false, true)).unwrap();
        assert!(f.is_fat);
        assert_eq!(f.entry_point, Some(0x1_0000_0000 + 0x4000));
    }

    #[test]
    fn rejects_encrypted() {
        let err = parse(&synth(true, false)).unwrap_err();
        assert!(
            matches!(err, MachoError::Encrypted { cryptid: 1, .. }),
            "{err:?}"
        );
    }

    #[test]
    fn decodes_chained_fixups_bind_and_rebase() {
        // Build a minimal image with __TEXT (seg 0) and __DATA (seg 1, vmaddr=0x1_0000_4000, fileoff=0x100)
        // plus LC_DYLD_CHAINED_FIXUPS pointing to a 1-bind + 1-rebase PTR_64_OFFSET chain.
        let mut img = vec![0u8; 0x300];
        // Header + 3 load commands: __TEXT, __DATA, LC_DYLD_CHAINED_FIXUPS
        let ncmds = 3u32;
        let sizeofcmds = 72u32 + 72 + 16;
        img[0..4].copy_from_slice(&MH_MAGIC_64.to_le_bytes());
        img[4..8].copy_from_slice(&CPU_TYPE_ARM64.to_le_bytes());
        img[12..16].copy_from_slice(&2u32.to_le_bytes());
        img[16..20].copy_from_slice(&ncmds.to_le_bytes());
        img[20..24].copy_from_slice(&sizeofcmds.to_le_bytes());

        let write_seg =
            |buf: &mut [u8], off: usize, name: &str, vm: u64, vms: u64, fo: u64, fs: u64| {
                buf[off..off + 4].copy_from_slice(&LC_SEGMENT_64.to_le_bytes());
                buf[off + 4..off + 8].copy_from_slice(&72u32.to_le_bytes());
                let mut nm = [0u8; 16];
                nm[..name.len()].copy_from_slice(name.as_bytes());
                buf[off + 8..off + 24].copy_from_slice(&nm);
                buf[off + 24..off + 32].copy_from_slice(&vm.to_le_bytes());
                buf[off + 32..off + 40].copy_from_slice(&vms.to_le_bytes());
                buf[off + 40..off + 48].copy_from_slice(&fo.to_le_bytes());
                buf[off + 48..off + 56].copy_from_slice(&fs.to_le_bytes());
            };
        write_seg(&mut img, 32, "__TEXT", 0x1_0000_0000, 0x4000, 0, 0x100);
        write_seg(&mut img, 104, "__DATA", 0x1_0000_4000, 0x4000, 0x100, 0x100);
        // LC_DYLD_CHAINED_FIXUPS at 176 -> dataoff=0x200, datasize=0x100
        img[176..180].copy_from_slice(&LC_DYLD_CHAINED_FIXUPS.to_le_bytes());
        img[180..184].copy_from_slice(&16u32.to_le_bytes());
        img[184..188].copy_from_slice(&0x200u32.to_le_bytes());
        img[188..192].copy_from_slice(&0x100u32.to_le_bytes());

        // Chain in __DATA at fileoff 0x100:
        // slot 0 (+0): BIND ordinal=0, next=2 (stride=4 -> +8 bytes)
        let bind_val: u64 = (1u64 << 63) | (2u64 << 51) | 0;
        img[0x100..0x108].copy_from_slice(&bind_val.to_le_bytes());
        // slot 1 (+8): REBASE target_offset=0x40, next=0
        let rebase_val: u64 = 0x40;
        img[0x108..0x110].copy_from_slice(&rebase_val.to_le_bytes());

        // dyld_chained_fixups_header at 0x200:
        // starts_offset=32, imports_offset=80, symbols_offset=96, imports_count=1, imports_format=1
        img[0x204..0x208].copy_from_slice(&32u32.to_le_bytes());
        img[0x208..0x20C].copy_from_slice(&80u32.to_le_bytes());
        img[0x20C..0x210].copy_from_slice(&96u32.to_le_bytes());
        img[0x210..0x214].copy_from_slice(&1u32.to_le_bytes());
        img[0x214..0x218].copy_from_slice(&1u32.to_le_bytes());

        // starts_in_image at 0x220: seg_count=2, seg0=0, seg1=12
        img[0x220..0x224].copy_from_slice(&2u32.to_le_bytes());
        img[0x224..0x228].copy_from_slice(&0u32.to_le_bytes());
        img[0x228..0x22C].copy_from_slice(&12u32.to_le_bytes());

        // starts_in_segment for __DATA at 0x22C:
        img[0x22C..0x230].copy_from_slice(&24u32.to_le_bytes()); // size
        img[0x230..0x232].copy_from_slice(&0x4000u16.to_le_bytes()); // page_size
        img[0x232..0x234].copy_from_slice(&6u16.to_le_bytes()); // DYLD_CHAINED_PTR_64_OFFSET
        img[0x234..0x23C].copy_from_slice(&0x100u64.to_le_bytes()); // seg_offset (fileoff)
        img[0x240..0x242].copy_from_slice(&1u16.to_le_bytes()); // page_count
        img[0x242..0x244].copy_from_slice(&0u16.to_le_bytes()); // page_start[0] = 0

        // imports[0] at 0x250: lib_ord=1, weak=0, name_offset=1
        let imp0: u32 = 1 | (1 << 9);
        img[0x250..0x254].copy_from_slice(&imp0.to_le_bytes());
        // symbols at 0x260: "\0_objc_msgSend\0"
        let syms = b"\0_objc_msgSend\0";
        img[0x260..0x260 + syms.len()].copy_from_slice(syms);

        let m = parse(&img).unwrap();
        assert!(m.has_chained_fixups);
        assert_eq!(m.imports.len(), 1);
        assert_eq!(m.imports[0].name, "_objc_msgSend");
        assert_eq!(m.imports[0].slot_vmaddr, Some(0x1_0000_4000));
        assert_eq!(m.rebases.len(), 1);
        assert_eq!(m.rebases[0].slot_vmaddr, 0x1_0000_4008);
        assert_eq!(m.rebases[0].target_vmaddr, 0x1_0000_0040);
    }

    #[test]
    fn rejects_bad_magic_and_x86() {
        assert!(matches!(
            parse(&[0u8; 64]).unwrap_err(),
            MachoError::BadMagic { .. }
        ));
        let mut b = synth(false, false);
        b[4..8].copy_from_slice(&CPU_TYPE_X86_64.to_le_bytes());
        assert!(matches!(
            parse(&b).unwrap_err(),
            MachoError::UnsupportedArch { .. }
        ));
    }
}
