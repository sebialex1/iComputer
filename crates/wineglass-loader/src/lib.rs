//! Segment mapping, import-resolution plan, and entry-point handling.
//!
//! The loader produces an explicit load plan first (see `LoadPlan`), then
//! materializes it into isolated bounds-checked guest memory. Import slots
//! are pointed at synthetic stub addresses; the runtime intercepts fetch at
//! those addresses and dispatches to registered handlers (or fails with the
//! symbol name, library, and call site).

#[cfg(test)]
mod diagnostic_marker_tests;
mod tlv;

use std::collections::BTreeMap;
use std::fmt;
use wineglass_macho::{ImportKind, MachO};
use wineglass_runtime::{
    CpuState, GuestMemory, Machine, ResolvedImport, StubRegistry, EXIT_SENTINEL, HEAP_BASE,
    HEAP_SIZE,
};

pub const STUB_REGION_BASE: u64 = 0x7F00_0000;
pub const STUB_STRIDE: u64 = 16;
pub const STACK_TOP: u64 = 0x7FFF_F000;
pub const STACK_SIZE: u64 = 0x10_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoaderError {
    Encrypted { cryptid: u32 },
    NoEntryPoint,
    NoSegments,
    ChainedFixupsUnsupported,
    Tls(&'static str),
    Memory(wineglass_runtime::memory::MemoryError),
}
impl fmt::Display for LoaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Encrypted { cryptid } => write!(
                f,
                "encrypted Mach-O rejected (cryptid={cryptid}); Wineglass does not bypass FairPlay/DRM — use an unencrypted, independently built binary"
            ),
            Self::NoEntryPoint => write!(f, "no entry point (LC_MAIN or LC_UNIXTHREAD) in Mach-O"),
            Self::NoSegments => write!(f, "no loadable segments in Mach-O"),
            Self::ChainedFixupsUnsupported => {
                write!(f, "LC_DYLD_CHAINED_FIXUPS present without classic bind info; phase 1 loader needs bind opcodes or indirect symbol pointers")
            }
            Self::Tls(reason) => write!(f, "Mach-O thread-local variables: {reason}"),
            Self::Memory(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for LoaderError {}
impl From<wineglass_runtime::memory::MemoryError> for LoaderError {
    fn from(e: wineglass_runtime::memory::MemoryError) -> Self {
        Self::Memory(e)
    }
}
type Result<T> = std::result::Result<T, LoaderError>;

#[derive(Debug, Clone)]
pub struct LoadPlan {
    pub entry_point: u64,
    pub segments_mapped: Vec<String>,
    pub resolved_imports: Vec<ResolvedImport>,
    pub missing_imports: Vec<String>,
    pub libraries: Vec<String>,
    pub warnings: Vec<String>,
}

impl LoadPlan {
    pub fn describe(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!("entry point: 0x{:x}\n", self.entry_point));
        s.push_str(&format!(
            "segments mapped: {}\n",
            self.segments_mapped.join(", ")
        ));
        s.push_str("imports:\n");
        for r in &self.resolved_imports {
            s.push_str(&format!(
                "  {} stub=0x{:x} {} library={}\n",
                r.name,
                r.stub_addr,
                if r.known { "[stubbed]" } else { "[MISSING]" },
                r.library.as_deref().unwrap_or("-")
            ));
        }
        for w in &self.warnings {
            s.push_str(&format!("warning: {w}\n"));
        }
        s
    }
}

fn defined_symbols(macho: &MachO) -> BTreeMap<&str, u64> {
    macho
        .symbols
        .iter()
        .filter(|s| !s.is_undefined && s.is_external && s.section_ordinal != 0 && s.value != 0)
        .map(|s| (s.name.as_str(), s.value))
        .collect()
}

/// Build the load plan without executing anything.
pub fn build_plan(macho: &MachO, stubs: &StubRegistry) -> Result<LoadPlan> {
    if macho.is_encrypted() {
        let cryptid = macho.encryption.as_ref().map(|e| e.cryptid).unwrap_or(0);
        return Err(LoaderError::Encrypted { cryptid });
    }
    let entry_point = macho.entry_point.ok_or(LoaderError::NoEntryPoint)?;
    if macho.segments.iter().all(|s| s.name == "__PAGEZERO") {
        return Err(LoaderError::NoSegments);
    }
    let mut warnings = Vec::new();
    if macho.has_chained_fixups && macho.imports.is_empty() && macho.rebases.is_empty() {
        warnings.push("LC_DYLD_CHAINED_FIXUPS present but no chained binds/rebases decoded".into());
    }

    let local = defined_symbols(macho);
    // Unique import names, first-seen order (stable + readable in logs).
    let mut names: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for imp in &macho.imports {
        if imp.name.is_empty() || local.contains_key(imp.name.as_str()) {
            continue;
        }
        if seen.insert(imp.name.as_str()) {
            names.push(imp.name.clone());
        }
    }

    let mut library_for: BTreeMap<String, Option<String>> = BTreeMap::new();
    for imp in &macho.imports {
        if let Some(lib) = macho.library_for_ordinal(imp.library_ordinal) {
            library_for
                .entry(imp.name.clone())
                .or_insert_with(|| Some(lib.to_string()));
        }
    }

    let mut resolved = Vec::new();
    let mut missing = Vec::new();
    for (i, name) in names.into_iter().enumerate() {
        let known = stubs.has_handler(&name) || stubs.data_word_u32(&name).is_some();
        if !known {
            missing.push(name.clone());
        }
        resolved.push(ResolvedImport {
            name: name.clone(),
            library: library_for.get(&name).cloned().unwrap_or(None),
            stub_addr: STUB_REGION_BASE + (i as u64) * STUB_STRIDE,
            known,
        });
    }

    Ok(LoadPlan {
        entry_point,
        segments_mapped: macho
            .segments
            .iter()
            .filter(|s| s.name != "__PAGEZERO")
            .map(|s| format!("{}@0x{:x}+0x{:x}", s.name, s.vmaddr, s.vmsize))
            .collect(),
        resolved_imports: resolved,
        missing_imports: missing,
        libraries: macho.libraries.clone(),
        warnings,
    })
}

/// Materialize a load plan into a ready-to-run `Machine`.
pub fn load(macho: &MachO, file_bytes: &[u8], mut stubs: StubRegistry) -> Result<Machine> {
    let plan = build_plan(macho, &stubs)?;
    stubs.set_resolved_imports(&plan.resolved_imports);
    let mut memory = GuestMemory::new();

    // Map stub region + stack.
    let stub_region_size = ((plan.resolved_imports.len() as u64) + 2) * STUB_STRIDE + 0x1000;
    memory.map_region(STUB_REGION_BASE, stub_region_size);
    memory.map_region(STACK_TOP - STACK_SIZE, STACK_SIZE);
    memory.map_region(EXIT_SENTINEL & !0xFFF, 0x1000);
    memory.map_region(HEAP_BASE, HEAP_SIZE);

    // Map segments (skip __PAGEZERO reservation).
    for seg in &macho.segments {
        if seg.name == "__PAGEZERO" || seg.vmsize == 0 {
            continue;
        }
        memory.map_region(seg.vmaddr, seg.vmsize);
        if seg.filesize > 0 {
            let fileoff = macho.thin_offset + seg.fileoff as usize;
            let end = (fileoff + seg.filesize as usize).min(file_bytes.len());
            if fileoff < end {
                memory.write_bytes(seg.vmaddr, &file_bytes[fileoff..end])?;
            }
        }
    }

    // Apply internal rebases (e.g. from LC_DYLD_CHAINED_FIXUPS).
    for reb in &macho.rebases {
        let _ = memory.write_u64(reb.slot_vmaddr, reb.target_vmaddr);
    }

    // Data imports point at mapped guest bytes, not callable handlers.
    for import in &plan.resolved_imports {
        if let Some(value) = stubs.data_word_u32(&import.name) {
            memory.write_u32(import.stub_addr, value)?;
        }
    }

    // A weak definition in the app wins over an unresolved external symbol.
    let local = defined_symbols(macho);
    let mut stub_by_name: BTreeMap<&str, u64> = plan
        .resolved_imports
        .iter()
        .map(|r| (r.name.as_str(), r.stub_addr))
        .collect();
    // A Darwin libc++ output string stream uses a virtual basic_ios base
    // and a stringbuf subobject. Data tables cannot share 16-byte stub slots.
    let vtt = "__ZTTNSt3__119basic_ostringstreamIcNS_11char_traitsIcEENS_9allocatorIcEEEE";
    let vtable = "__ZTVNSt3__119basic_ostringstreamIcNS_11char_traitsIcEENS_9allocatorIcEEEE";
    let buf = "__ZTVNSt3__115basic_stringbufIcNS_11char_traitsIcEENS_9allocatorIcEEEE";
    let write = "__ZNSt3__115basic_streambufIcNS_11char_traitsIcEEE6xsputnEPKcl";
    if stub_by_name.contains_key(vtt) && stub_by_name.contains_key(buf) {
        if let (Some(base), Some(&writer)) = (memory.allocate_scratch(512), stub_by_name.get(write))
        {
            let table = base + 64;
            let buffer = base + 256;
            memory.write_u64(table, 112)?;
            memory.write_u64(base, table + 24)?;
            memory.write_u64(base + 8, table + 24)?;
            memory.write_u64(base + 16, table + 64)?;
            memory.write_u64(base + 24, table + 64)?;
            memory.write_u64(buffer + 16 + 96, writer)?;
            stub_by_name.insert(vtt, base);
            stub_by_name.insert(vtable, table);
            stub_by_name.insert(buf, buffer);
        }
    }
    // stringstream has an additional output subobject at +16. The
    // virtual basic_ios subobject is shared by the two stream bases.
    for (vtt, vtable, ios, dual) in [
        (
            "__ZTTNSt3__118basic_stringstreamIcNS_11char_traitsIcEENS_9allocatorIcEEEE",
            "__ZTVNSt3__118basic_stringstreamIcNS_11char_traitsIcEENS_9allocatorIcEEEE",
            128,
            true,
        ),
        (
            "__ZTTNSt3__119basic_istringstreamIcNS_11char_traitsIcEENS_9allocatorIcEEEE",
            "__ZTVNSt3__119basic_istringstreamIcNS_11char_traitsIcEENS_9allocatorIcEEEE",
            120,
            false,
        ),
    ] {
        if !stub_by_name.contains_key(vtt) {
            continue;
        }
        if let Some(base) = memory.allocate_scratch(256) {
            let table = base + 80;
            memory.write_u64(table, ios)?;
            let primary = table + 24;
            let secondary = table + 64;
            let common = if dual { table + 104 } else { secondary };
            if dual {
                memory.write_u64(secondary - 24, ios - 16)?;
            }
            let slots = if dual {
                vec![
                    primary, primary, primary, common, secondary, common, common, secondary,
                    common, secondary,
                ]
            } else {
                vec![primary, primary, common, common]
            };
            for (i, pointer) in slots.into_iter().enumerate() {
                memory.write_u64(base + 8 * i as u64, pointer)?;
            }
            stub_by_name.insert(vtt, base);
            stub_by_name.insert(vtable, table);
        }
    }
    for imp in &macho.imports {
        if matches!(
            imp.kind,
            ImportKind::Bind | ImportKind::LazyBind | ImportKind::WeakBind | ImportKind::Indirect
        ) {
            if let (Some(slot), Some(stub)) = (
                imp.slot_vmaddr,
                local
                    .get(imp.name.as_str())
                    .or_else(|| stub_by_name.get(imp.name.as_str())),
            ) {
                let _ = memory.write_u64(slot, stub.wrapping_add_signed(imp.addend));
            }
        }
    }

    // CPU state: LC_MAIN convention (argc, argv, envp, apple).
    let mut cpu = CpuState::new(plan.entry_point, STACK_TOP - 0x1000);
    cpu.x[0] = 1; // argc
                  // argv strings at top of stack; argv[0] = "app", argv[1] = NULL.
    let argv0_addr = STACK_TOP - 0x800;
    memory.write_bytes(argv0_addr, b"app\0")?;
    let argv_ptr_addr = STACK_TOP - 0x810;
    memory.write_u64(argv_ptr_addr, argv0_addr)?;
    memory.write_u64(argv_ptr_addr + 8, 0)?;
    cpu.x[1] = argv_ptr_addr;
    cpu.x[2] = 0; // envp NULL
    cpu.x[3] = 0; // apple NULL
    cpu.x[30] = EXIT_SENTINEL; // `ret` from main exits the process

    let bootstrap = stub_by_name.get("__tlv_bootstrap").copied();
    let marker_imports = Machine::OPEN_GLES_DIAGNOSTIC_MARKERS
        .into_iter()
        .filter_map(|name| {
            Some((
                *stub_by_name.get(name)?,
                macho.verified_eager_function_library(name)?,
            ))
        })
        .collect::<Vec<_>>();
    let mut machine = Machine::new(cpu, memory, stubs, plan.resolved_imports);
    for (addr, library) in marker_imports {
        machine.certify_opengles_diagnostic_marker(addr, library);
    }
    tlv::configure(macho, &mut machine, bootstrap)?;
    Ok(machine)
}

/// Run S_MOD_INIT_FUNC_POINTERS and S_INIT_FUNC_OFFSETS in image order after binding and before main.
pub fn initialize(
    macho: &MachO,
    machine: &mut Machine,
) -> std::result::Result<(), wineglass_runtime::ExecError> {
    let args = [machine.cpu.x[0], machine.cpu.x[1], machine.cpu.x[2], 0, 0];
    for section in &macho.sections {
        let stride = match section.flags & 0xff {
            9 => 8,
            0x16 => 4,
            _ => continue,
        };
        let count = section.size / stride;
        for i in 0..count {
            let slot = section.addr.wrapping_add(i * stride);
            let addr = if stride == 4 {
                let base = macho
                    .segments
                    .iter()
                    .find(|seg| seg.name == "__TEXT")
                    .map_or(0, |seg| seg.vmaddr);
                base.wrapping_add(machine.memory.read_u32(slot)? as u64)
            } else {
                machine.memory.read_u64(slot)?
            };
            eprintln!(
                "[wineglass:loader] initializer {}/{count} at {addr:#x}",
                i + 1
            );
            machine.call_guest(addr, &args, &[], 1_000_000)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wineglass_macho::parse;

    fn fixture() -> Vec<u8> {
        std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/hello.macho"
        ))
        .expect("fixtures/hello.macho (build via fixtures/build_hello.sh)")
    }

    #[test]
    fn plan_for_hello_fixture() {
        let data = fixture();
        let m = parse(&data).unwrap();
        let stubs = StubRegistry::with_builtins();
        let plan = build_plan(&m, &stubs).unwrap();
        assert!(plan.entry_point != 0);
        assert!(
            plan.resolved_imports.iter().any(|r| r.name == "_write"),
            "{:?}",
            plan.resolved_imports
        );
        // _write resolves via the "write" builtin alias.
        let w = plan
            .resolved_imports
            .iter()
            .find(|r| r.name == "_write")
            .unwrap();
        assert!(w.known, "_write should resolve via the write builtin alias");
    }

    #[test]
    fn mach_task_self_data_binding_is_readable_and_used_by_semaphore_create() {
        let data = fixture();
        let mut macho = parse(&data).unwrap();
        let slot = macho
            .segments
            .iter()
            .find(|seg| seg.name != "__PAGEZERO" && seg.vmsize >= 32)
            .unwrap()
            .vmaddr;
        macho.imports.push(wineglass_macho::Import {
            name: "_mach_task_self_".into(),
            library_ordinal: 0,
            kind: ImportKind::Bind,
            slot_vmaddr: Some(slot),
            addend: 0,
        });
        macho.imports.push(wineglass_macho::Import {
            name: "_semaphore_create".into(),
            library_ordinal: 0,
            kind: ImportKind::UndefinedSymbol,
            slot_vmaddr: None,
            addend: 0,
        });
        let stubs = StubRegistry::with_builtins();
        let plan = build_plan(&macho, &stubs).unwrap();
        assert!(!stubs.has_handler("_mach_task_self_"));
        assert!(!plan
            .missing_imports
            .iter()
            .any(|name| name == "_mach_task_self_"));
        let create = plan
            .resolved_imports
            .iter()
            .find(|import| import.name == "_semaphore_create")
            .unwrap()
            .stub_addr;
        let mut m = load(&macho, &data, stubs).unwrap();
        let guest_data = m.memory.read_u64(slot).unwrap();
        let task = m.memory.read_u32(guest_data).unwrap();
        assert_ne!(task, 0);
        let out = slot + 8;
        assert_eq!(
            m.call_guest(create, &[u64::from(task), out, 0, 0], &[], 64)
                .unwrap()
                .exit_code,
            0
        );
        assert_ne!(m.memory.read_u32(out).unwrap(), 0);
    }

    #[test]
    fn init_offsets_are_packed_32_bit_values_relative_to_text() {
        let data = fixture();
        let mut macho = parse(&data).unwrap();
        let base = macho
            .segments
            .iter()
            .find(|seg| seg.name == "__TEXT")
            .unwrap()
            .vmaddr;
        let mut m = load(&macho, &data, StubRegistry::with_builtins()).unwrap();
        let mut section = macho.sections[0].clone();
        section.flags = 0x16;
        section.addr = base + 64;
        section.size = 8;
        macho.sections = vec![section];
        for (off, value) in [
            (64, 128),
            (68, 136),
            (128, 0x52800028), // mov w8, #1
            (132, 0xd65f03c0), // ret
            (136, 0x52800048), // mov w8, #2
            (140, 0xd65f03c0),
        ] {
            m.memory.write_u32(base + off, value).unwrap();
        }
        let entry = m.cpu.pc;
        let steps = m.steps;
        initialize(&macho, &mut m).unwrap();
        assert_eq!(m.cpu.pc, entry);
        assert_eq!(m.steps - steps, 4);
    }

    #[test]
    fn darwin_tlv_copies_the_macho_template_separately_for_each_guest_thread() {
        use wineglass_macho::{Import, Section, Segment};

        const BASE: u64 = 0x1_0010_0000;
        const DESC_DATA: u64 = BASE + 0x100;
        const DESC_BSS: u64 = BASE + 0x118;
        const HANDLE: u64 = BASE + 0x180;
        const RESULT: u64 = BASE + 0x188;
        let mut bytes = fixture();
        let mut macho = parse(&bytes).unwrap();
        let fileoff = bytes.len();
        bytes.resize(fileoff + 0x1000, 0);
        let code = [
            0xa9bf_7bfdu32, // STP X29,X30,[SP,#-16]!
            0xf940_0008,    // LDR X8,[X0] (descriptor thunk)
            0xd63f_0100,    // BLR X8 (X0 is still the descriptor)
            0xaa00_03e9,    // MOV X9,X0
            0xb940_0120,    // LDR W0,[X9]
            0x1100_0400,    // ADD W0,W0,#1
            0xb900_0120,    // STR W0,[X9]
            0xa8c1_7bfd,    // LDP X29,X30,[SP],#16
            0xd65f_03c0,    // RET
        ];
        for (i, word) in code.into_iter().enumerate() {
            bytes[fileoff + i * 4..fileoff + i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        bytes[fileoff + 0x128..fileoff + 0x130].copy_from_slice(&0x10u64.to_le_bytes());
        bytes[fileoff + 0x140..fileoff + 0x144].copy_from_slice(&7u32.to_le_bytes());
        bytes[fileoff + 0x150..fileoff + 0x160].fill(0xff);
        macho.segments.push(Segment {
            name: "__TLS_TEST".into(),
            vmaddr: BASE,
            vmsize: 0x1000,
            fileoff: fileoff as u64,
            filesize: 0x1000,
            maxprot: 7,
            initprot: 7,
        });
        for (name, offset, size, kind) in [
            ("__thread_vars", 0x100, 48, 0x13),
            ("__thread_data", 0x140, 8, 0x11),
            ("__thread_bss", 0x150, 16, 0x12),
        ] {
            macho.sections.push(Section {
                name: name.into(),
                segname: "__TLS_TEST".into(),
                addr: BASE + offset,
                size,
                offset: if kind == 0x12 {
                    0
                } else {
                    (fileoff as u64 + offset) as u32
                },
                align: if kind == 0x12 { 4 } else { 3 },
                flags: kind,
                reserved1: 0,
                reserved2: 0,
            });
        }
        for (name, slot) in [
            ("__tlv_bootstrap", Some(DESC_DATA)),
            ("__tlv_bootstrap", Some(DESC_BSS)),
            ("_pthread_create", None),
            ("_pthread_join", None),
        ] {
            macho.imports.push(Import {
                name: name.into(),
                library_ordinal: 0,
                kind: if slot.is_some() {
                    ImportKind::Bind
                } else {
                    ImportKind::UndefinedSymbol
                },
                slot_vmaddr: slot,
                addend: 0,
            });
        }
        let stubs = StubRegistry::with_builtins();
        let plan = build_plan(&macho, &stubs).unwrap();
        let address = |name| {
            plan.resolved_imports
                .iter()
                .find(|r| r.name == name)
                .unwrap()
                .stub_addr
        };
        let mut m = load(&macho, &bytes, stubs).unwrap();
        assert_eq!(m.call_guest_callback(BASE, &[DESC_DATA], &[], 64), Ok(8));
        assert_eq!(m.call_guest_callback(BASE, &[DESC_DATA], &[], 64), Ok(9));
        assert_eq!(m.call_guest_callback(BASE, &[DESC_BSS], &[], 64), Ok(1));

        for (descriptor, expected) in [(DESC_DATA, 8), (DESC_BSS, 1)] {
            assert_eq!(
                m.call_guest_callback(
                    address("_pthread_create"),
                    &[HANDLE, 0, BASE, descriptor],
                    &[],
                    64
                ),
                Ok(0)
            );
            let handle = m.memory.read_u64(HANDLE).unwrap();
            assert_eq!(
                m.call_guest_callback(address("_pthread_join"), &[handle, RESULT], &[], 64),
                Ok(0)
            );
            assert_eq!(m.memory.read_u64(RESULT).unwrap(), expected);
        }
        assert_eq!(m.call_guest_callback(BASE, &[DESC_DATA], &[], 64), Ok(10));
        assert_eq!(m.call_guest_callback(BASE, &[DESC_BSS], &[], 64), Ok(2));
        assert_eq!(
            m.memory.read_u32(BASE + 0x140).unwrap(),
            7,
            "image template was not mutated"
        );
    }

    #[test]
    fn hello_runs_end_to_end_headless() {
        let data = fixture();
        let m = parse(&data).unwrap();
        let stubs = StubRegistry::with_builtins();
        let mut machine = load(&m, &data, stubs).unwrap();
        let out = machine.run(1_000_000).unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(
            out.stdout, "hello from iOS\n",
            "stub log: {:?}",
            out.stub_log
        );
    }
}
