//! zlib's guest CRC-32 ABI for asset stream checksums.
use super::{stub_handler, GuestMemory, StubOutcome, StubRegistry};

const MAX_CRC_BYTES: u32 = 64 * 1024 * 1024;
const CHUNK_BYTES: u32 = 64 * 1024;

pub(super) fn install(reg: &mut StubRegistry) {
    reg.register(
        "crc32",
        stub_handler(|a, mem, _| {
            let [seed, buf, len, ..] = a.args;
            // Darwin uLong is 64-bit, but the CRC state is only 32 bits.
            // zlib's buffer length is a C uInt, even on a 64-bit guest.
            checksum(mem, seed as u32, buf, len as u32)
        }),
    );
}

fn bad_address() -> StubOutcome {
    eprintln!("[wineglass:zlib] crc32 input range is not mapped in guest memory");
    StubOutcome::Exit(139)
}

fn checksum(mem: &GuestMemory, seed: u32, buf: u64, len: u32) -> StubOutcome {
    // zlib initializes the checksum when the input pointer is NULL.
    if buf == 0 {
        return StubOutcome::Return(0);
    }
    if len == 0 {
        return StubOutcome::Return(u64::from(seed));
    }
    if len > MAX_CRC_BYTES {
        eprintln!("[wineglass:zlib] crc32 input exceeds the 64 MiB per-call limit");
        return StubOutcome::Exit(1);
    }
    if !mem.is_mapped(buf, u64::from(len)) {
        return bad_address();
    }

    let mut hasher = crc32fast::Hasher::new_with_initial(seed);
    for offset in (0..len).step_by(CHUNK_BYTES as usize) {
        let n = (len - offset).min(CHUNK_BYTES);
        let Some(address) = buf.checked_add(u64::from(offset)) else {
            return bad_address();
        };
        let Ok(bytes) = mem.read_bytes(address, n as usize) else {
            return bad_address();
        };
        hasher.update(&bytes);
    }
    StubOutcome::Return(u64::from(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (StubRegistry, GuestMemory) {
        let mut reg = StubRegistry::new();
        install(&mut reg);
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_bytes(0x1000, b"123456789").unwrap();
        (reg, mem)
    }

    fn call(reg: &mut StubRegistry, mem: &mut GuestMemory, seed: u64, buf: u64, len: u64) -> u64 {
        match outcome(reg, mem, seed, buf, len) {
            StubOutcome::Return(v) => v,
            out => panic!("crc32: {out:?}"),
        }
    }

    fn outcome(
        reg: &mut StubRegistry,
        mem: &mut GuestMemory,
        seed: u64,
        buf: u64,
        len: u64,
    ) -> StubOutcome {
        reg.dispatch("_crc32", [seed, buf, len, 0, 0, 0, 0, 0], 0, 0, 0, mem)
            .expect("guest crc32 with Mach-O spelling")
    }

    #[test]
    fn guest_crc32_matches_the_standard_check_value() {
        let (mut reg, mut mem) = setup();
        assert_eq!(call(&mut reg, &mut mem, 0, 0x1000, 9), 0xcbf4_3926);
        assert_eq!(
            call(
                &mut reg,
                &mut mem,
                0xface_feed_0000_0000,
                0x1000,
                0x1234_5678_0000_0009
            ),
            0xcbf4_3926
        );
    }

    #[test]
    fn guest_crc32_continues_across_split_calls() {
        let (mut reg, mut mem) = setup();
        let first = call(&mut reg, &mut mem, 0, 0x1000, 5);
        assert_eq!(first, 0xcbf5_3a1c);
        assert_eq!(call(&mut reg, &mut mem, first, 0x1005, 4), 0xcbf4_3926);
    }

    #[test]
    fn guest_crc32_continues_across_internal_chunk_boundaries() {
        let (mut reg, mut mem) = setup();
        let n = CHUNK_BYTES + 17;
        let bytes: Vec<_> = (0..n).map(|i| i as u8).collect();
        mem.map_region(0x8000, u64::from(n));
        mem.write_bytes(0x8000, &bytes).unwrap();
        assert_eq!(
            call(&mut reg, &mut mem, 0, 0x8000, u64::from(n)),
            0x047a_a6bc
        );
    }

    #[test]
    fn guest_crc32_distinguishes_null_from_empty_buffers() {
        let (mut reg, mut mem) = setup();
        assert_eq!(call(&mut reg, &mut mem, 0x1234_5678, 0, 42), 0);
        assert_eq!(
            call(&mut reg, &mut mem, 0xface_feed_1234_5678, 0x9000, 0),
            0x1234_5678
        );
    }

    #[test]
    fn guest_crc32_rejects_unmapped_or_excessive_input_without_a_partial_checksum() {
        let (mut reg, mut mem) = setup();
        assert_eq!(
            outcome(&mut reg, &mut mem, 1, 0x1fff, 2),
            StubOutcome::Exit(139)
        );
        assert_eq!(
            outcome(&mut reg, &mut mem, 1, u64::MAX - 3, 8),
            StubOutcome::Exit(139)
        );
        let oversized = u64::from(MAX_CRC_BYTES) + 1;
        mem.map_region(0x100_0000, oversized);
        assert_eq!(
            outcome(&mut reg, &mut mem, 1, 0x100_0000, oversized),
            StubOutcome::Exit(1)
        );
    }
}
