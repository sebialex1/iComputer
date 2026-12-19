//! Materialize the Mach-O TLS template from typed image sections after fixups.

use super::{LoaderError, Result};
use wineglass_macho::MachO;
use wineglass_runtime::cpu::{
    MachoTlvImage, MACHO_TLV_DESCRIPTOR_SIZE, MACHO_TLV_MAX_ALIGNMENT, MACHO_TLV_MAX_DESCRIPTORS,
    MACHO_TLV_MAX_TEMPLATE,
};
use wineglass_runtime::Machine;

const S_THREAD_LOCAL_REGULAR: u32 = 0x11;
const S_THREAD_LOCAL_ZEROFILL: u32 = 0x12;
const S_THREAD_LOCAL_VARIABLES: u32 = 0x13;
const S_THREAD_LOCAL_INIT_FUNCTION_POINTERS: u32 = 0x15;
const SECTION_TYPE: u32 = 0xff;

pub(super) fn configure(
    macho: &MachO,
    machine: &mut Machine,
    bootstrap: Option<u64>,
) -> Result<()> {
    let bad = LoaderError::Tls;
    let mut descriptors = Vec::new();
    let mut template_sections = Vec::new();
    let mut has_init_functions = false;
    for section in macho.sections.iter().filter(|section| section.size != 0) {
        match section.flags & SECTION_TYPE {
            S_THREAD_LOCAL_VARIABLES => {
                if section.size % MACHO_TLV_DESCRIPTOR_SIZE != 0
                    || !machine.memory.is_mapped(section.addr, section.size)
                {
                    return Err(bad("malformed TLV descriptor section"));
                }
                let count = section.size / MACHO_TLV_DESCRIPTOR_SIZE;
                if count > (MACHO_TLV_MAX_DESCRIPTORS - descriptors.len()) as u64 {
                    return Err(bad("excessive TLV descriptor count"));
                }
                descriptors
                    .extend((0..count).map(|i| section.addr + i * MACHO_TLV_DESCRIPTOR_SIZE));
            }
            S_THREAD_LOCAL_REGULAR | S_THREAD_LOCAL_ZEROFILL => template_sections.push(section),
            S_THREAD_LOCAL_INIT_FUNCTION_POINTERS => has_init_functions = true,
            _ => {}
        }
    }
    if descriptors.is_empty() {
        return Ok(());
    }

    template_sections.sort_unstable_by_key(|section| section.addr);
    let original_base = template_sections
        .first()
        .ok_or(bad("TLV template is absent"))?
        .addr;
    let mut end = original_base;
    let mut alignment = 1;
    for section in &template_sections {
        let align = 1u64
            .checked_shl(section.align)
            .filter(|&value| value <= MACHO_TLV_MAX_ALIGNMENT)
            .ok_or(bad("excessive TLV template alignment"))?;
        if section.addr < end
            || section.addr % align != 0
            || !machine.memory.is_mapped(section.addr, section.size)
        {
            return Err(bad("overlapping or invalid TLV template section"));
        }
        end = section
            .addr
            .checked_add(section.size)
            .ok_or(bad("TLV size overflow"))?;
        alignment = alignment.max(align);
    }
    let size = end - original_base;
    if size == 0 || size > MACHO_TLV_MAX_TEMPLATE {
        return Err(bad("excessive TLV template size"));
    }
    let mut template = vec![0; size as usize];
    for section in template_sections {
        if section.flags & SECTION_TYPE == S_THREAD_LOCAL_REGULAR {
            let at = (section.addr - original_base) as usize;
            let bytes = machine
                .memory
                .read_bytes(section.addr, section.size as usize)?;
            template[at..at + bytes.len()].copy_from_slice(&bytes);
        }
    }
    let bootstrap = bootstrap.ok_or(bad("missing TLV bootstrap import"))?;
    machine
        .install_macho_tlv(
            MachoTlvImage {
                original_base,
                alignment,
                template,
                descriptors,
                has_init_functions,
            },
            bootstrap,
        )
        .map_err(bad)
}
