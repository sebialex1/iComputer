//! Bounded NSString/NSData public adapters. No knowledge of app data formats.
use super::{bundle_file_manager, FrameworkState};
use std::borrow::Cow;
use std::collections::HashMap;
use wineglass_runtime::memory::PAGE_SIZE;
use wineglass_runtime::{stubs::StubArgs, GuestMemory};

const MAX_TEXT: usize = 1024 * 1024;
const MAX_BYTE_VIEWS: usize = 4096;
const MAX_BYTE_MAPPINGS: u64 = 64 * 1024 * 1024;

// Public NSStringEncoding values used by the supported conversions.
const ASCII: u64 = 1;
const UTF8: u64 = 4;
const ISO_LATIN_1: u64 = 5;

fn string_value<'a>(
    state: &'a FrameworkState,
    object: u64,
    args: &StubArgs,
    memory: &GuestMemory,
) -> Option<Cow<'a, str>> {
    if let Some(class) = state.objc.object_class(object) {
        if !state.objc.is_subclass_of(class, "NSString") {
            return None;
        }
        let text = state.get_string(object)?;
        return (text.len() <= MAX_TEXT).then_some(Cow::Borrowed(text));
    }
    // Reuse the validated, bounded bridge for guest constant CFStrings. Do
    // not treat arbitrary object pointers as C strings.
    bundle_file_manager::path_string(state, args, memory, object)
}

pub(super) fn copy_string(
    state: &mut FrameworkState,
    args: &StubArgs,
    memory: &GuestMemory,
) -> u64 {
    let Some(text) = string_value(state, args.args[2], args, memory).map(Cow::into_owned) else {
        return 0;
    };
    state.ns_string(text)
}

pub(super) fn encode_string(
    state: &mut FrameworkState,
    args: &StubArgs,
    memory: &GuestMemory,
) -> u64 {
    let Some(text) = string_value(state, args.args[0], args, memory) else {
        return 0;
    };
    let bytes = match args.args[2] {
        UTF8 => Some(text.as_bytes().to_vec()),
        ASCII if text.is_ascii() => Some(text.as_bytes().to_vec()),
        ISO_LATIN_1 => text
            .chars()
            .map(|ch| u8::try_from(u32::from(ch)).ok())
            .collect(),
        _ => None,
    };
    let Some(bytes) = bytes else { return 0 };
    let data = state.objc.alloc_object("NSData");
    state.data_blobs.insert(data, bytes);
    data
}

/// Stable guest addresses for immutable NSData values. Objects currently live
/// until the guest closes; releasing or reusing addresses early would break
/// the public bytes pointer contract. Runtime memory and mappings are capped.
#[derive(Debug, Clone, Default)]
pub(super) struct ByteViews {
    address: HashMap<u64, u64>,
    mapped: u64,
}

impl ByteViews {
    pub(super) fn address(&mut self, data: u64, bytes: &[u8], memory: &mut GuestMemory) -> u64 {
        if bytes.is_empty() {
            return 0;
        }
        if let Some(&address) = self.address.get(&data) {
            return address;
        }
        let needed = (bytes.len() as u64).saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let Some(total) = self.mapped.checked_add(needed) else {
            return 0;
        };
        if self.address.len() >= MAX_BYTE_VIEWS || total > MAX_BYTE_MAPPINGS {
            return 0;
        }
        let Some(address) = memory.allocate_scratch(needed) else {
            return 0;
        };
        if memory.write_bytes(address, bytes).is_err() {
            memory.release_scratch(address);
            return 0;
        }
        self.mapped = total;
        self.address.insert(data, address);
        address
    }
}
