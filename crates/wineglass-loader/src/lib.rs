//! Segment mapping, import-resolution plan, and entry-point handling.
//!
//! The loader produces an explicit load plan first (see `LoadPlan`), then
//! materializes it into isolated bounds-checked guest memory. Import slots
//! are pointed at synthetic stub addresses; the runtime intercepts fetch at
//! those addresses and dispatches to registered handlers (or fails with the
//! symbol name, library, and call site).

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
        let known = stubs.has_handler(&name);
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

    // A weak definition in the app wins over an unresolved external symbol.
    let local = defined_symbols(macho);
    let stub_by_name: BTreeMap<&str, u64> = plan
        .resolved_imports
        .iter()
        .map(|r| (r.name.as_str(), r.stub_addr))
        .collect();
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

    Ok(Machine::new(cpu, memory, stubs, plan.resolved_imports))
}

/// Run S_MOD_INIT_FUNC_POINTERS in image order after binding and before main.
pub fn initialize(
    macho: &MachO,
    machine: &mut Machine,
) -> std::result::Result<(), wineglass_runtime::ExecError> {
    let args = [machine.cpu.x[0], machine.cpu.x[1], machine.cpu.x[2], 0, 0];
    for section in macho.sections.iter().filter(|s| s.flags & 0xff == 9) {
        let count = section.size / 8;
        for i in 0..count {
            let addr = machine.memory.read_u64(section.addr.wrapping_add(i * 8))?;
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
