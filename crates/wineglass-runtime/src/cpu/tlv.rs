//! Darwin ARM64 static thread-local variable descriptors. The loader installs
//! one independent template per Mach-O image loaded by an interpreter.

use super::{ExecError, Machine, EXIT_SENTINEL};
use std::collections::BTreeMap;

pub const MACHO_TLV_MAX_TEMPLATE: u64 = 1024 * 1024;
pub const MACHO_TLV_MAX_ALIGNMENT: u64 = 64 * 1024;
pub const MACHO_TLV_MAX_DESCRIPTORS: usize = 8192;
pub const MACHO_TLV_DESCRIPTOR_SIZE: u64 = 24;
const MAX_EXIT_CALLBACKS_PER_THREAD: usize = 128;
// Private equivalent of dyld's image key, outside the guest POSIX-key namespace.
const IMAGE_KEY: u64 = 0x1_0000;

pub struct MachoTlvImage {
    pub original_base: u64,
    pub alignment: u64,
    pub template: Vec<u8>,
    pub descriptors: Vec<u64>,
    pub has_init_functions: bool,
}

struct Image {
    original_base: u64,
    alignment: u64,
    template: Vec<u8>,
    descriptors: BTreeMap<u64, u64>,
    has_init_functions: bool,
}

struct Block {
    base: u64,
    backing: u64,
}

#[derive(Default)]
struct Terminators {
    pending: Vec<(u64, u64)>,
    registrations: usize,
}

#[derive(Default)]
pub(super) struct ThreadLocals {
    image: Option<Image>,
    blocks: BTreeMap<u64, Block>,
    terminators: BTreeMap<u64, Terminators>,
}

impl Machine {
    /// Called once by the loader, after applying normal Mach-O imports/rebases.
    /// No guest code runs and no per-thread blocks have been allocated yet.
    pub fn install_macho_tlv(
        &mut self,
        metadata: MachoTlvImage,
        bootstrap: u64,
    ) -> Result<(), &'static str> {
        let MachoTlvImage {
            original_base,
            alignment,
            template,
            descriptors,
            has_init_functions,
        } = metadata;
        if self.tlv.image.is_some()
            || !alignment.is_power_of_two()
            || alignment > MACHO_TLV_MAX_ALIGNMENT
            || template.is_empty()
            || template.len() as u64 > MACHO_TLV_MAX_TEMPLATE
            || descriptors.is_empty()
            || descriptors.len() > MACHO_TLV_MAX_DESCRIPTORS
        {
            return Err("unsupported TLV image size or layout");
        }
        if !self.stub_for_addr(bootstrap).is_some_and(|import| {
            import.known && import.name.trim_start_matches('_') == "tlv_bootstrap"
        }) {
            return Err("missing Mach-O TLV bootstrap import");
        }
        let mut offsets = BTreeMap::new();
        for descriptor in descriptors {
            if descriptor % 8 != 0 || !self.memory.is_mapped(descriptor, MACHO_TLV_DESCRIPTOR_SIZE)
            {
                return Err("invalid static TLV descriptor address");
            }
            let offset = self
                .memory
                .read_u64(descriptor + 16)
                .map_err(|_| "unreadable static TLV descriptor offset")?;
            if offset >= template.len() as u64 || offsets.insert(descriptor, offset).is_some() {
                return Err("invalid or duplicate static TLV descriptor offset");
            }
        }
        // The conventional three-word descriptor is {thunk, dyld key, offset}.
        // Validate every descriptor before changing any guest bytes.
        for &descriptor in offsets.keys() {
            self.memory
                .write_u64(descriptor, bootstrap)
                .map_err(|_| "unwritable static TLV thunk")?;
            self.memory
                .write_u64(descriptor + 8, IMAGE_KEY)
                .map_err(|_| "unwritable static TLV key")?;
        }
        self.tlv.image = Some(Image {
            original_base,
            alignment,
            template,
            descriptors: offsets,
            has_init_functions,
        });
        Ok(())
    }

    pub(super) fn macho_tlv_address(&mut self, descriptor: u64) -> Result<u64, ExecError> {
        let image = self
            .tlv
            .image
            .as_ref()
            .ok_or(ExecError::Tlv("image not configured"))?;
        let &offset = image
            .descriptors
            .get(&descriptor)
            .ok_or(ExecError::Tlv("unknown descriptor"))?;
        if self.memory.read_u64(descriptor + 8).ok() != Some(IMAGE_KEY)
            || self.memory.read_u64(descriptor + 16).ok() != Some(offset)
        {
            return Err(ExecError::Tlv("damaged descriptor"));
        }
        if image.has_init_functions {
            return Err(ExecError::Tlv(
                "Mach-O TLV initializer sections are not supported",
            ));
        }

        let id = self.threads.current_id();
        if let Some(block) = self.tlv.blocks.get(&id) {
            return Ok(block.base + offset);
        }
        let length = image.template.len() as u64 + image.alignment - 1;
        let backing = self
            .memory
            .allocate_scratch(length)
            .ok_or(ExecError::Tlv("guest thread-local storage exhausted"))?;
        // Preserve the template's alignment residue: its first section may
        // require less alignment than a later section.
        let base = backing + (image.original_base.wrapping_sub(backing) & (image.alignment - 1));
        if let Err(error) = self.memory.write_bytes(base, &image.template) {
            self.memory.release_scratch(backing);
            return Err(error.into());
        }
        self.tlv.blocks.insert(id, Block { base, backing });
        Ok(base + offset)
    }

    pub(super) fn register_macho_tlv_exit(
        &mut self,
        function: u64,
        argument: u64,
    ) -> Result<(), ExecError> {
        if function == 0
            || function % 4 != 0
            || (!self.memory.is_mapped(function, 4) && self.stub_for_addr(function).is_none())
            || function == EXIT_SENTINEL
        {
            return Err(ExecError::Tlv("invalid destructor address"));
        }
        let id = self.threads.current_id();
        let list = self.tlv.terminators.entry(id).or_default();
        if list.registrations >= MAX_EXIT_CALLBACKS_PER_THREAD {
            return Err(ExecError::Tlv("destructor registration limit exceeded"));
        }
        list.registrations += 1;
        list.pending.push((function, argument));
        Ok(())
    }

    pub(super) fn run_next_macho_tlv_exit(&mut self, id: u64) -> bool {
        let Some((function, argument)) = self
            .tlv
            .terminators
            .get_mut(&id)
            .and_then(|list| list.pending.pop())
        else {
            return false;
        };
        // Same ABI as guest pthread-key destructors; keep the variable block
        // alive until the worker has finished both destructor families.
        self.cpu.pc = function;
        self.cpu.x[0] = argument;
        self.cpu.x[30] = EXIT_SENTINEL;
        true
    }

    pub(super) fn discard_macho_tlv(&mut self, id: u64) {
        self.tlv.terminators.remove(&id);
        if let Some(block) = self.tlv.blocks.remove(&id) {
            self.memory.release_scratch(block.backing);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CpuState, GuestMemory, ResolvedImport, StubRegistry};

    const WORKER: u64 = 0x1100;
    const FIRST: u64 = 0x1200;
    const SECOND: u64 = 0x1240;
    const DESCRIPTOR: u64 = 0x1500;
    const OBS: u64 = 0x1600;
    const BOOTSTRAP: u64 = 0x1a00;
    const ATEXIT: u64 = 0x1a10;
    const CREATE: u64 = 0x1a20;
    const JOIN: u64 = 0x1a30;

    fn stub(name: &str, address: u64) -> ResolvedImport {
        ResolvedImport {
            name: name.into(),
            library: None,
            stub_addr: address,
            known: true,
        }
    }

    fn adr(pc: u64, target: u64, rd: u32) -> u32 {
        let imm = (target.wrapping_sub(pc) as u32) & 0x1f_ffff;
        0x1000_0000 | (imm & 3) << 29 | (imm >> 2) << 5 | rd
    }

    fn bl(pc: u64, target: u64) -> u32 {
        0x9400_0000 | ((target.wrapping_sub(pc) >> 2) as u32 & 0x03ff_ffff)
    }

    fn code(memory: &mut GuestMemory, pc: u64, words: &[u32]) {
        for (i, &word) in words.iter().enumerate() {
            memory.write_u32(pc + i as u64 * 4, word).unwrap();
        }
    }

    fn machine_with_tlv(offset: u64, initializers: bool) -> Machine {
        let mut memory = GuestMemory::new();
        memory.map_region(0x1000, 0x1000);
        memory.write_u64(DESCRIPTOR + 16, offset).unwrap();
        let mut m = Machine::new(
            CpuState::new(0, 0),
            memory,
            StubRegistry::with_builtins(),
            vec![
                stub("__tlv_bootstrap", BOOTSTRAP),
                stub("__tlv_atexit", ATEXIT),
                stub("_pthread_create", CREATE),
                stub("_pthread_join", JOIN),
            ],
        );
        m.install_macho_tlv(
            MachoTlvImage {
                original_base: 0x1508,
                alignment: 64,
                template: vec![0; 64],
                descriptors: vec![DESCRIPTOR],
                has_init_functions: initializers,
            },
            BOOTSTRAP,
        )
        .unwrap();
        m
    }

    #[test]
    fn darwin_tlv_exit_runs_lifo_on_the_owning_guest_stack_before_free_and_join() {
        let mut m = machine_with_tlv(0, false);
        code(
            &mut m.memory,
            WORKER,
            &[
                0xa9be_53f3, // STP X19,X20,[SP,#-32]!
                0xa901_7bfd, // STP X29,X30,[SP,#16]
                0xf940_0008, // LDR X8,[X0]
                0xd63f_0100, // BLR X8 (TLV bootstrap).
                0xaa00_03f3, // MOV X19,X0
                0x5280_00e8, // MOV W8,#7
                0xb900_0268, // STR W8,[X19]
                adr(WORKER + 28, FIRST, 0),
                0xaa13_03e1, // MOV X1,X19
                bl(WORKER + 36, ATEXIT),
                adr(WORKER + 40, SECOND, 0),
                0xaa13_03e1, // MOV X1,X19
                bl(WORKER + 48, ATEXIT),
                0x5280_0540, // MOV W0,#42
                0xa941_7bfd, // LDP X29,X30,[SP,#16]
                0xa8c2_53f3, // LDP X19,X20,[SP],#32
                0xd65f_03c0, // RET
            ],
        );
        code(
            &mut m.memory,
            FIRST,
            &[
                0xb940_0009, // LDR W9,[X0]
                adr(FIRST + 4, OBS, 8),
                0xb900_0109, // STR W9,[X8]
                0xf900_0500, // STR X0,[X8,#8]
                0xd65f_03c0, // RET
            ],
        );
        code(
            &mut m.memory,
            SECOND,
            &[
                0xb940_0009, // LDR W9,[X0]
                0x1100_0529, // ADD W9,W9,#1
                0xb900_0009, // STR W9,[X0]
                0xd65f_03c0, // RET
            ],
        );
        let handle = OBS + 16;
        let result = OBS + 24;
        assert_eq!(
            m.call_guest_callback(CREATE, &[handle, 0, WORKER, DESCRIPTOR], &[], 64),
            Ok(0)
        );
        let tid = m.memory.read_u64(handle).unwrap();
        assert_eq!(m.call_guest_callback(JOIN, &[tid, result], &[], 128), Ok(0));
        assert_eq!(m.memory.read_u64(result).unwrap(), 42);
        assert_eq!(
            m.memory.read_u32(OBS).unwrap(),
            8,
            "last registration ran first"
        );
        let released = m.memory.read_u64(OBS + 8).unwrap();
        assert_ne!(released, 0);
        assert!(
            !m.memory.is_mapped(released, 4),
            "TLV storage freed only after destructors"
        );
    }

    #[test]
    fn darwin_tlv_preserves_later_alignment_and_rejects_non_descriptor_addresses() {
        let mut m = machine_with_tlv(56, false);
        let aligned = m
            .call_guest_callback(BOOTSTRAP, &[DESCRIPTOR], &[], 16)
            .unwrap();
        assert_ne!(aligned, 0);
        assert_eq!(aligned % 64, 0);
        assert_eq!(
            m.call_guest_callback(BOOTSTRAP, &[DESCRIPTOR], &[], 16),
            Ok(aligned)
        );
        assert!(matches!(
            m.call_guest_callback(BOOTSTRAP, &[DESCRIPTOR + 8], &[], 16),
            Err(ExecError::Tlv(_))
        ));
        m.memory.write_u64(DESCRIPTOR + 16, 64).unwrap();
        assert!(matches!(
            m.call_guest_callback(BOOTSTRAP, &[DESCRIPTOR], &[], 16),
            Err(ExecError::Tlv(_))
        ));
        let mut dynamic = machine_with_tlv(0, true);
        assert!(matches!(
            dynamic.call_guest_callback(BOOTSTRAP, &[DESCRIPTOR], &[], 16),
            Err(ExecError::Tlv(
                "Mach-O TLV initializer sections are not supported"
            ))
        ));
    }
}
