//! Read-only AudioFileID ABI over guest callbacks and an owned MP3 packet table.
//! The client context is opaque; this provider never opens a host path.
use super::audio_file_mp3::{Mp3Error, Mp3File, MAX_SOURCE_BYTES, MP3_FILE_TYPE};
use super::audio_queue_api::{fourcc, ApiTrace};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use wineglass_runtime::stubs::{
    stub_handler, GuestCallback, GuestCallbackResult, StubOutcome, StubRegistry,
};
use wineglass_runtime::GuestMemory;

const PARAM: i32 = -50;
const EOF: i32 = -39;
const NOT_OPEN: i32 = -38;
const NO_MEMORY: i32 = -108;
const BAD_PROPERTY_SIZE: i32 = i32::from_be_bytes(*b"!siz");
const UNSUPPORTED_PROPERTY: i32 = i32::from_be_bytes(*b"pty?");
const UNSUPPORTED_FILE: i32 = i32::from_be_bytes(*b"typ?");
const UNSUPPORTED_FORMAT: i32 = i32::from_be_bytes(*b"fmt?");
const INVALID_FILE: i32 = i32::from_be_bytes(*b"dta?");
const INVALID_PACKET: i32 = i32::from_be_bytes(*b"pck?");

const MAX_FILES: usize = 32;
const MAX_AGGREGATE_BYTES: usize = 64 * 1024 * 1024;
const READ_CHUNK: usize = 1024 * 1024;
const MAX_READ_CALLS: usize = 63; // One of the engine's 64 calls is GetSize.
const SCRATCH_DATA: u64 = 8;
const MAX_PACKET_OUTPUT: u32 = 4096;
const MAX_PACKET_BYTES: u32 = 8 * 1024 * 1024;
const FIRST_HANDLE: u64 = 0x5200_0000;

fn w0(status: i32) -> u64 {
    u64::from(status as u32)
}
fn result(status: i32) -> StubOutcome {
    StubOutcome::Return(w0(status))
}
fn done(status: i32) -> GuestCallbackResult {
    GuestCallbackResult::Return(w0(status))
}
fn mp3_error(error: Mp3Error) -> i32 {
    match error {
        Mp3Error::InvalidFile => INVALID_FILE,
        Mp3Error::Unsupported => UNSUPPORTED_FORMAT,
        Mp3Error::Limit => NO_MEMORY,
        Mp3Error::InvalidPacketOffset => INVALID_PACKET,
    }
}

/// Validate actual bytes to be written, including aliased count/descriptor
/// pointers, before making any guest-visible output writes.
fn outputs(mem: &GuestMemory, ranges: &[(u64, u64)]) -> bool {
    for (i, &(base, len)) in ranges.iter().enumerate() {
        if len == 0 {
            continue;
        }
        let Some(end) = base.checked_add(len) else {
            return false;
        };
        if base == 0 || !mem.is_mapped(base, len) {
            return false;
        }
        for &(other, size) in &ranges[..i] {
            if size > 0 && other < end && base < other.saturating_add(size) {
                return false;
            }
        }
    }
    true
}

struct Entry {
    file: Mp3File,
    source_size: usize,
}

struct Files {
    next: u64,
    live: BTreeMap<u64, Entry>,
    live_bytes: usize,
    pending_count: usize,
    pending_bytes: usize,
}

impl Default for Files {
    fn default() -> Self {
        Self {
            next: FIRST_HANDLE,
            live: BTreeMap::new(),
            live_bytes: 0,
            pending_count: 0,
            pending_bytes: 0,
        }
    }
}

type Table = Arc<Mutex<Files>>;

#[derive(Default)]
struct Progress {
    declared: usize,
    bytes: Vec<u8>,
    calls: usize,
    committed: bool,
}

struct OpenRequest {
    trace: Arc<ApiTrace>,
    caller: u64,
    table: Table,
    client: u64,
    read: u64,
    output: u64,
    scratch: u64,
    progress: Mutex<Progress>,
}

impl Drop for OpenRequest {
    fn drop(&mut self) {
        let progress = self.progress.get_mut().unwrap_or_else(|e| e.into_inner());
        if !progress.committed {
            let mut table = self.table.lock().unwrap_or_else(|e| e.into_inner());
            table.pending_count -= 1;
            table.pending_bytes -= progress.declared;
        }
    }
}

impl OpenRequest {
    fn trace(&self, status: i32, stage: &str) -> GuestCallbackResult {
        self.trace.log(
            Some(status),
            false,
            format_args!(
                "AudioFileOpenWithCallbacks caller={:#x} stage={stage}",
                self.caller
            ),
        );
        done(status)
    }

    fn size_returned(
        self: &Arc<Self>,
        raw_size: u64,
        mem: &mut GuestMemory,
    ) -> GuestCallbackResult {
        let requested = raw_size as i64;
        if requested <= 0 {
            return self.trace(INVALID_FILE, "get-size");
        }
        self.trace.log(
            None,
            false,
            format_args!(
                "AudioFileOpenWithCallbacks caller={:#x} source_bytes={requested} stage=get-size",
                self.caller
            ),
        );
        let size = requested as u64;
        if size > MAX_SOURCE_BYTES as u64 {
            return self.trace(NO_MEMORY, "read-budget");
        }
        let size = size as usize;
        {
            let mut progress = self.progress.lock().unwrap();
            let mut table = self.table.lock().unwrap();
            if table.live_bytes + table.pending_bytes + size > MAX_AGGREGATE_BYTES
                || progress.bytes.try_reserve_exact(size).is_err()
            {
                return self.trace(NO_MEMORY, "read-budget");
            }
            table.pending_bytes += size;
            progress.declared = size;
        }
        self.read_next(mem)
    }

    fn read_next(self: &Arc<Self>, mem: &mut GuestMemory) -> GuestCallbackResult {
        let (position, request) = {
            let mut progress = self.progress.lock().unwrap();
            if progress.calls >= MAX_READ_CALLS {
                return self.trace(NO_MEMORY, "read-budget");
            }
            let offset = progress.bytes.len();
            progress.calls += 1;
            (
                offset as u64,
                (progress.declared - offset).min(READ_CHUNK) as u32,
            )
        };
        // UInt32 actualCount, independent of the file data destination. The
        // engine owns this one scratch allocation through the entire chain.
        if request == 0 || mem.write_u32(self.scratch, 0).is_err() {
            return self.trace(PARAM, "read-validation");
        }
        let open = self.clone();
        let args = [
            self.client,
            position,
            u64::from(request),
            self.scratch + SCRATCH_DATA,
            self.scratch,
            0,
            0,
            0,
        ];
        GuestCallbackResult::Call(GuestCallback::new(self.read, args, move |ret, mem| {
            open.read_returned(ret.x[0] as u32 as i32, request, mem)
        }))
    }

    fn read_returned(
        self: &Arc<Self>,
        status: i32,
        requested: u32,
        mem: &mut GuestMemory,
    ) -> GuestCallbackResult {
        if status != 0 {
            return self.trace(status, "client-read");
        }
        let Ok(count) = mem.read_u32(self.scratch) else {
            return self.trace(PARAM, "read-validation");
        };
        if count > requested {
            return self.trace(PARAM, "read-validation");
        }
        if count == 0 {
            return self.trace(EOF, "client-read-zero");
        }
        let Ok(new_bytes) = mem.read_bytes(self.scratch + SCRATCH_DATA, count as usize) else {
            return self.trace(PARAM, "read-validation");
        };
        let finished = {
            let mut progress = self.progress.lock().unwrap();
            progress.bytes.extend(new_bytes);
            if progress.bytes.len() == progress.declared {
                Some(std::mem::take(&mut progress.bytes))
            } else {
                None
            }
        };
        if let Some(bytes) = finished {
            let parsed = match Mp3File::parse(bytes) {
                Ok(file) => file,
                Err(error) => return self.trace(mp3_error(error), "parse-mp3"),
            };
            return self.trace(self.commit(parsed, mem), "commit");
        }
        self.read_next(mem)
    }

    fn commit(&self, file: Mp3File, mem: &mut GuestMemory) -> i32 {
        if !outputs(mem, &[(self.output, 8)]) {
            return PARAM;
        }
        let mut progress = self.progress.lock().unwrap();
        let mut table = self.table.lock().unwrap();
        let handle = table.next;
        let Some(next) = handle.checked_add(8) else {
            return NO_MEMORY;
        };
        if mem.write_u64(self.output, handle).is_err() {
            return PARAM;
        }
        let size = progress.declared;
        table.next = next;
        table.pending_count -= 1;
        table.pending_bytes -= size;
        table.live_bytes += size;
        table.live.insert(
            handle,
            Entry {
                file,
                source_size: size,
            },
        );
        progress.committed = true;
        0
    }
}

fn open(
    table: &Table,
    a: [u64; 8],
    mem: &mut GuestMemory,
    trace: Arc<ApiTrace>,
    caller: u64,
) -> StubOutcome {
    // AudioFileOpenWithCallbacks(
    //   client, read, write, getSize, setSize, fileTypeHint, outAudioFile).
    // Only read and getSize are called; no mutation API is registered.
    let [client, read, _, get_size, _, type_hint, output, _] = a;
    if read == 0 || get_size == 0 || !outputs(mem, &[(output, 8)]) {
        return result(PARAM);
    }
    let type_hint = type_hint as u32;
    if type_hint != 0 && type_hint != MP3_FILE_TYPE {
        return result(UNSUPPORTED_FILE);
    }
    {
        let mut table = table.lock().unwrap();
        if table.live.len() + table.pending_count >= MAX_FILES {
            return result(NO_MEMORY);
        }
        table.pending_count += 1;
    }
    let Some(scratch) = mem.allocate_scratch(READ_CHUNK as u64 + SCRATCH_DATA) else {
        table.lock().unwrap().pending_count -= 1;
        return result(NO_MEMORY);
    };
    let request = Arc::new(OpenRequest {
        trace,
        caller,
        table: table.clone(),
        client,
        read,
        output,
        scratch,
        progress: Mutex::new(Progress::default()),
    });
    StubOutcome::GuestCallback(
        GuestCallback::new(get_size, [client, 0, 0, 0, 0, 0, 0, 0], move |ret, mem| {
            request.size_returned(ret.x[0], mem)
        })
        .with_scratch(scratch),
    )
}

fn property(table: &Table, a: [u64; 8]) -> Result<Vec<u8>, i32> {
    let table = table.lock().unwrap();
    let entry = table.live.get(&a[0]).ok_or(NOT_OPEN)?;
    entry.file.property(a[1] as u32).ok_or(UNSUPPORTED_PROPERTY)
}

fn property_info(table: &Table, a: [u64; 8], mem: &mut GuestMemory) -> StubOutcome {
    // AudioFileGetPropertyInfo(file, property, UInt32* size?, UInt32* writable?).
    let bytes = match property(table, a) {
        Ok(bytes) => bytes,
        Err(error) => return result(error),
    };
    let size = a[2];
    let writable = a[3];
    if !outputs(
        mem,
        &[
            (size, if size == 0 { 0 } else { 4 }),
            (writable, if writable == 0 { 0 } else { 4 }),
        ],
    ) {
        return result(PARAM);
    }
    if (size != 0 && mem.write_u32(size, bytes.len() as u32).is_err())
        || (writable != 0 && mem.write_u32(writable, 0).is_err())
    {
        return result(PARAM);
    }
    result(0)
}

fn get_property(table: &Table, a: [u64; 8], mem: &mut GuestMemory) -> StubOutcome {
    let bytes = match property(table, a) {
        Ok(bytes) => bytes,
        Err(error) => return result(error),
    };
    let size = a[2];
    if !outputs(mem, &[(size, 4)]) {
        return result(PARAM);
    }
    let Ok(cap) = mem.read_u32(size) else {
        return result(PARAM);
    };
    if cap < bytes.len() as u32 {
        return result(BAD_PROPERTY_SIZE);
    }
    if !outputs(mem, &[(size, 4), (a[3], bytes.len() as u64)])
        || mem.write_bytes(a[3], &bytes).is_err()
        || mem.write_u32(size, bytes.len() as u32).is_err()
    {
        return result(PARAM);
    }
    result(0)
}

fn read_packets(table: &Table, a: [u64; 8], mem: &mut GuestMemory) -> StubOutcome {
    // AudioFileReadPacketData(file, useCache, ioNumBytes, outPacketDescriptions,
    //                          Int64 startingPacket, ioNumPackets, outBuffer).
    let [handle, _, io_bytes, desc, start, io_packets, output, _] = a;
    let table = table.lock().unwrap();
    let Some(entry) = table.live.get(&handle) else {
        return result(NOT_OPEN);
    };
    if !outputs(mem, &[(io_bytes, 4), (io_packets, 4)]) {
        return result(PARAM);
    }
    let (Ok(bytes), Ok(packets)) = (mem.read_u32(io_bytes), mem.read_u32(io_packets)) else {
        return result(PARAM);
    };
    let read = match entry.file.read_packets(
        start as i64,
        packets.min(MAX_PACKET_OUTPUT),
        bytes.min(MAX_PACKET_BYTES),
    ) {
        Ok(read) => read,
        Err(error) => return result(mp3_error(error)),
    };
    let count = read.descriptions.len();
    let desc_bytes = if desc != 0 { count as u64 * 16 } else { 0 };
    if !outputs(
        mem,
        &[
            (io_bytes, 4),
            (io_packets, 4),
            (output, read.bytes.len() as u64),
            (desc, desc_bytes),
        ],
    ) {
        return result(PARAM);
    }
    if mem.write_bytes(output, read.bytes).is_err() {
        return result(PARAM);
    }
    if desc != 0 {
        for (i, packet) in read.descriptions.iter().enumerate() {
            if mem.write_bytes(desc + i as u64 * 16, packet).is_err() {
                return result(PARAM);
            }
        }
    }
    if mem.write_u32(io_bytes, read.bytes.len() as u32).is_err()
        || mem.write_u32(io_packets, count as u32).is_err()
    {
        return result(PARAM);
    }
    result(if read.eof { EOF } else { 0 })
}

pub(super) fn install(reg: &mut StubRegistry) {
    let table = Arc::new(Mutex::new(Files::default()));
    let trace = Arc::new(ApiTrace::default());
    let files = table.clone();
    let open_trace = trace.clone();
    reg.register(
        "AudioFileOpenWithCallbacks",
        stub_handler(move |a, mem, _| {
            let outcome = open(&files, a.args, mem, open_trace.clone(), a.call_site);
            if open_trace.enabled { open_trace.log(status(&outcome), false, format_args!(
                "AudioFileOpenWithCallbacks caller={:#x} type={} read={:#x} get_size={:#x} stage=entry",
                a.call_site, fourcc(a.args[5] as u32), a.args[1], a.args[3])); }
            outcome
        }),
    );
    for (name, action) in [
        (
            "AudioFileGetPropertyInfo",
            property_info as fn(&Table, [u64; 8], &mut GuestMemory) -> StubOutcome,
        ),
        ("AudioFileGetProperty", get_property),
        ("AudioFileReadPacketData", read_packets),
    ] {
        let files = table.clone();
        let trace = trace.clone();
        reg.register(
            name,
            stub_handler(move |a, mem, _| {
                let outcome = action(&files, a.args, mem);
                if !trace.enabled {
                    return outcome;
                }
                let detail = if name == "AudioFileReadPacketData" {
                    format!(
                        "packet_start={} packet_count={:?} out_bytes={:?}",
                        a.args[4] as i64,
                        mem.read_u32(a.args[5]).ok(),
                        mem.read_u32(a.args[2]).ok()
                    )
                } else {
                    format!("property={}", fourcc(a.args[1] as u32))
                };
                trace.log(
                    status(&outcome),
                    name == "AudioFileReadPacketData",
                    format_args!(
                        "{name} caller={:#x} file={:#x} {detail}",
                        a.call_site, a.args[0]
                    ),
                );
                outcome
            }),
        );
    }
    reg.register(
        "AudioFileClose",
        stub_handler(move |a, _, _| {
            let mut files = table.lock().unwrap();
            let code = if let Some(entry) = files.live.remove(&a.args[0]) {
                files.live_bytes -= entry.source_size;
                0
            } else {
                NOT_OPEN
            };
            trace.log(
                Some(code),
                false,
                format_args!("AudioFileClose caller={:#x}", a.call_site),
            );
            result(code)
        }),
    );
}

fn status(outcome: &StubOutcome) -> Option<i32> {
    match outcome {
        StubOutcome::Return(raw) => Some(*raw as u32 as i32),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wineglass_runtime::{CpuState, Machine, ResolvedImport};

    const OPEN: u64 = 0x1_0000;
    const INFO: u64 = 0x1_0010;
    const GET: u64 = 0x1_0020;
    const READ: u64 = 0x1_0030;
    const CLOSE: u64 = 0x1_0040;
    const SIZE_IMP: u64 = 0x1000;
    const READ_IMP: u64 = 0x1100;
    const OVERREPORT_IMP: u64 = 0x1200;
    const CLIENT: u64 = 0x1400;
    const HANDLE: u64 = 0x1500;
    const COUNT: u64 = 0x1510;
    const BYTES: u64 = 0x1514;
    const PROPERTY: u64 = 0x1600;
    const SOURCE: u64 = 0x2000;
    const PACKETS: u64 = 0x3000;
    const DESCRIPTIONS: u64 = 0x5000;

    fn fixture() -> Machine {
        let mut registry = StubRegistry::new();
        install(&mut registry);
        let imports = [
            (OPEN, "_AudioFileOpenWithCallbacks"),
            (INFO, "_AudioFileGetPropertyInfo"),
            (GET, "_AudioFileGetProperty"),
            (READ, "_AudioFileReadPacketData"),
            (CLOSE, "_AudioFileClose"),
        ]
        .into_iter()
        .map(|(stub_addr, name)| {
            assert!(registry.has_handler(name));
            ResolvedImport {
                name: name.into(),
                stub_addr,
                known: true,
                library: None,
            }
        })
        .collect();
        let mut memory = GuestMemory::new();
        memory.map_region(0x1000, 0x9000);
        let mut source = vec![0u8; 417 * 3];
        for frame in source.chunks_exact_mut(417) {
            frame[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x40]);
        }
        memory.write_bytes(SOURCE, &source).unwrap();
        memory.write_u64(CLIENT, source.len() as u64).unwrap();
        memory.write_u64(CLIENT + 8, SOURCE).unwrap();
        let code = [
            // size(client) => *(UInt64*)client
            (SIZE_IMP, vec![0xf940_0000, 0xd65f_03c0]),
            // read(client,pos,requested,out,&actual): cap each response to
            // 256 bytes, copy from guest memory and count each real callback.
            (
                READ_IMP,
                vec![
                    0xf940_0405,
                    0x8b01_00a5,
                    0x7104_005f,
                    0x5280_2007,
                    0x1a87_9042,
                    0xb900_0082,
                    0xb940_1007,
                    0x1100_04e7,
                    0xb900_1007,
                    0x3400_00a2,
                    0x3840_14a6,
                    0x3800_1466,
                    0x7100_0442,
                    0x54ff_ffa1,
                    0x5280_0000,
                    0xd65f_03c0,
                ],
            ),
            // read(...): report one more byte than requested. Provider must
            // reject the bogus count before touching AudioFileID.
            (
                OVERREPORT_IMP,
                vec![0x1100_0442, 0xb900_0082, 0x5280_0000, 0xd65f_03c0],
            ),
        ];
        for (start, words) in code {
            for (i, word) in words.into_iter().enumerate() {
                memory.write_u32(start + 4 * i as u64, word).unwrap();
            }
        }
        Machine::new(CpuState::new(0, 0x9800), memory, registry, imports)
    }

    fn call(machine: &mut Machine, stub: u64, args: &[u64]) -> i32 {
        machine
            .call_guest_callback(stub, args, &[], 50_000)
            .unwrap() as u32 as i32
    }

    #[test]
    fn real_guest_callbacks_drive_registered_audio_file_abi() {
        let mut m = fixture();
        assert_eq!(
            call(
                &mut m,
                OPEN,
                &[
                    CLIENT,
                    READ_IMP,
                    0,
                    SIZE_IMP,
                    0,
                    MP3_FILE_TYPE as u64,
                    HANDLE
                ]
            ),
            0
        );
        assert_eq!(m.memory.read_u32(CLIENT + 16).unwrap(), 5);
        let file = m.memory.read_u64(HANDLE).unwrap();
        assert_eq!(file, FIRST_HANDLE);
        assert!(!m.memory.is_mapped(0x6000_0000, 4));
        let format = u32::from_be_bytes(*b"dfmt") as u64;
        assert_eq!(call(&mut m, INFO, &[file, format, BYTES, COUNT]), 0);
        assert_eq!(m.memory.read_u32(BYTES).unwrap(), 40);
        assert_eq!(m.memory.read_u32(COUNT).unwrap(), 0);
        assert_eq!(call(&mut m, GET, &[file, format, BYTES, PROPERTY]), 0);
        assert_eq!(m.memory.read_u64(PROPERTY).unwrap(), 44100f64.to_bits());
        assert_eq!(
            m.memory.read_u32(PROPERTY + 8).unwrap(),
            u32::from_be_bytes(*b".mp3")
        );
        assert_eq!(m.memory.read_u32(PROPERTY + 28).unwrap(), 2);

        m.memory.write_u32(BYTES, 834).unwrap();
        m.memory.write_u32(COUNT, 2).unwrap();
        assert_eq!(
            call(
                &mut m,
                READ,
                &[file, 0, BYTES, DESCRIPTIONS, 0, COUNT, PACKETS]
            ),
            0
        );
        assert_eq!(m.memory.read_u32(BYTES).unwrap(), 834);
        assert_eq!(m.memory.read_u32(COUNT).unwrap(), 2);
        assert_eq!(m.memory.read_u64(DESCRIPTIONS).unwrap(), 0);
        assert_eq!(m.memory.read_u32(DESCRIPTIONS + 12).unwrap(), 417);
        assert_eq!(m.memory.read_u64(DESCRIPTIONS + 16).unwrap(), 417);
        assert_eq!(
            m.memory.read_bytes(PACKETS, 834),
            m.memory.read_bytes(SOURCE, 834)
        );

        m.memory.write_u32(BYTES, 834).unwrap();
        m.memory.write_u32(COUNT, 2).unwrap();
        assert_eq!(
            call(&mut m, READ, &[file, 0, BYTES, 0, 2, COUNT, PACKETS]),
            EOF
        );
        assert_eq!(m.memory.read_u32(BYTES).unwrap(), 417);
        assert_eq!(m.memory.read_u32(COUNT).unwrap(), 1);
        assert_eq!(call(&mut m, CLOSE, &[file]), 0);
        assert_eq!(call(&mut m, INFO, &[file, format, 0, 0]), NOT_OPEN);
        assert_eq!(call(&mut m, CLOSE, &[file]), NOT_OPEN);
    }

    #[test]
    fn invalid_guest_outputs_and_bad_callback_counts_do_not_fabricate_success() {
        let mut m = fixture();
        m.memory.write_u64(HANDLE, 0x1234).unwrap();
        assert_eq!(
            call(&mut m, OPEN, &[CLIENT, READ_IMP, 0, SIZE_IMP, 0, 0, 0]),
            PARAM
        );
        assert_eq!(
            call(
                &mut m,
                OPEN,
                &[CLIENT, OVERREPORT_IMP, 0, SIZE_IMP, 0, 0, HANDLE]
            ),
            PARAM
        );
        assert_eq!(m.memory.read_u64(HANDLE).unwrap(), 0x1234);
        assert!(!m.memory.is_mapped(0x6000_0000, 4));
        assert_eq!(
            call(&mut m, OPEN, &[CLIENT, READ_IMP, 0, SIZE_IMP, 0, 0, HANDLE]),
            0
        );
        let file = m.memory.read_u64(HANDLE).unwrap();
        assert_eq!(file, FIRST_HANDLE);
        let format = u32::from_be_bytes(*b"dfmt") as u64;
        m.memory.write_u32(BYTES, 4).unwrap();
        assert_eq!(
            call(&mut m, GET, &[file, format, BYTES, PROPERTY]),
            BAD_PROPERTY_SIZE
        );
        assert_eq!(m.memory.read_u32(BYTES).unwrap(), 4);
        m.memory.write_u32(BYTES, 834).unwrap();
        m.memory.write_u32(COUNT, 2).unwrap();
        assert_eq!(
            call(&mut m, READ, &[file, 0, BYTES, BYTES, 0, COUNT, PACKETS]),
            PARAM
        );
        assert_eq!(m.memory.read_u32(BYTES).unwrap(), 834);
        assert_eq!(m.memory.read_u32(COUNT).unwrap(), 2);
        assert_eq!(m.memory.read_u32(PACKETS).unwrap(), 0);
    }
}
