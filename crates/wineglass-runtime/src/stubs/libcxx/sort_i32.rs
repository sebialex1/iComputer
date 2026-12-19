//! Imported Darwin libc++ sort specialization for signed 32-bit integers.

use crate::{
    stubs::{stub_handler, StubOutcome},
    GuestMemory, StubRegistry,
};

// This caps guest-directed work and keeps scratch use at or below 32 MiB.
const MAX_SORT_BYTES: u64 = 16 * 1024 * 1024;

pub(super) fn install(reg: &mut StubRegistry) {
    // void __sort<__less<int,int>&,int*>(int*,int*,__less<int,int>&).
    // Only this concrete, stateless signed-int comparator is handled here.
    reg.register(
        "_ZNSt3__16__sortIRNS_6__lessIiiEEPiEEvT0_S5_T_",
        stub_handler(|a, mem, _| {
            let [first, last, ..] = a.args;
            match sort(mem, first, last) {
                Ok(()) => StubOutcome::Return(0),
                Err(message) => {
                    eprintln!(
                        "[compatibility] libc++ signed-int sort: {message} at call_site={:#x}",
                        a.call_site
                    );
                    StubOutcome::Exit(134)
                }
            }
        }),
    );
}

fn sort(mem: &mut GuestMemory, first: u64, last: u64) -> Result<(), &'static str> {
    if (first | last) & 3 != 0 {
        return Err("misaligned int iterator");
    }
    let byte_len = last.checked_sub(first).ok_or("reversed iterator range")?;
    if byte_len == 0 {
        // Equal iterators need not be dereferenceable, including a null
        // empty vector and aligned one-past-the-end iterators.
        return Ok(());
    }
    if byte_len > MAX_SORT_BYTES {
        return Err("int iterator range exceeds the supported size");
    }
    if first == 0 || !mem.is_mapped(first, byte_len) {
        return Err("unmapped int iterator range");
    }
    if byte_len == 4 {
        return Ok(());
    }

    let mut raw = mem
        .read_bytes(first, byte_len as usize)
        .map_err(|_| "unmapped int iterator range")?;
    let mut values = Vec::new();
    values
        .try_reserve_exact(raw.len() / 4)
        .map_err(|_| "sort allocation failed")?;
    values.extend(
        raw.chunks_exact(4)
            .map(|p| i32::from_le_bytes(p.try_into().unwrap())),
    );
    values.sort_unstable();
    for (p, value) in raw.chunks_exact_mut(4).zip(values) {
        p.copy_from_slice(&value.to_le_bytes());
    }
    // A single bounds-checked write publishes the complete sorted range.
    mem.write_bytes(first, &raw)
        .map_err(|_| "unmapped int iterator range")
}

#[cfg(test)]
mod tests {
    use crate::{stubs::StubOutcome, GuestMemory, StubRegistry};

    const SYMBOL: &str = "__ZNSt3__16__sortIRNS_6__lessIiiEEPiEEvT0_S5_T_";
    const BEGIN: u64 = 0x1004;

    fn call(
        r: &mut StubRegistry,
        m: &mut GuestMemory,
        first: u64,
        last: u64,
    ) -> Option<StubOutcome> {
        // x2 is a reference to the stateless std::__less<int,int> functor.
        r.dispatch(SYMBOL, [first, last, 0x3000, 0, 0, 0, 0, 0], 0, 0, 0, m)
    }

    fn fixture() -> (StubRegistry, GuestMemory) {
        let r = StubRegistry::with_builtins();
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 0x40);
        m.map_region(0x3000, 1);
        m.write_u32(0x1000, 0x1dec_0ded).unwrap();
        m.write_bytes(0x3000, &[0x21]).unwrap();
        (r, m)
    }

    #[test]
    fn exact_libcxx_import_sorts_signed_i32s_with_duplicates_in_place() {
        let (mut r, mut m) = fixture();
        let input = [-1, 128, i32::MIN, 0, -444, i32::MAX, 128, -1];
        for (i, n) in input.into_iter().enumerate() {
            m.write_u32(BEGIN + 4 * i as u64, n as u32).unwrap();
        }
        let end = BEGIN + 4 * input.len() as u64;
        m.write_u32(end, 0xdead_beef).unwrap();
        assert_eq!(
            call(&mut r, &mut m, BEGIN, end),
            Some(StubOutcome::Return(0))
        );
        let actual: Vec<i32> = (0..input.len())
            .map(|i| m.read_u32(BEGIN + 4 * i as u64).unwrap() as i32)
            .collect();
        assert_eq!(actual, [i32::MIN, -444, -1, -1, 0, 128, 128, i32::MAX]);
        assert_eq!(m.read_u32(BEGIN - 4).unwrap(), 0x1dec_0ded);
        assert_eq!(m.read_u32(end).unwrap(), 0xdead_beef);
        assert_eq!(m.read_bytes(0x3000, 1).unwrap(), [0x21]);
    }

    #[test]
    fn exact_libcxx_import_can_sort_empty_and_single_element_ranges() {
        let (mut r, mut m) = fixture();
        m.write_u32(BEGIN, u32::MAX).unwrap();
        assert_eq!(call(&mut r, &mut m, 0, 0), Some(StubOutcome::Return(0)));
        assert_eq!(
            call(&mut r, &mut m, 0x1040, 0x1040),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(
            call(&mut r, &mut m, BEGIN, BEGIN + 4),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(m.read_u32(BEGIN).unwrap(), u32::MAX);
    }

    #[test]
    fn exact_libcxx_import_rejects_bad_ranges_without_writing_a_prefix() {
        let (mut r, mut m) = fixture();
        m.map_region(0x8000, 32 * 1024 * 1024);
        m.write_u32(BEGIN, 70).unwrap();
        m.write_u32(BEGIN + 4, u32::MAX).unwrap();
        m.write_u32(0x8000, 0x1234_5678).unwrap();
        let before = m.read_bytes(0x1000, 0x40).unwrap();
        for (first, last) in [
            (BEGIN + 4, BEGIN),
            (BEGIN + 1, BEGIN + 1),
            (BEGIN + 1, BEGIN + 8),
            (BEGIN, BEGIN + 7),
            (0, BEGIN),
            (BEGIN, 0x1044),
            (u64::MAX - 7, u64::MAX - 3),
            (0x8000, 0x8000 + 32 * 1024 * 1024),
        ] {
            assert_eq!(
                call(&mut r, &mut m, first, last),
                Some(StubOutcome::Exit(134)),
                "unexpected status for {first:#x}..{last:#x}"
            );
            assert_eq!(m.read_bytes(0x1000, 0x40).unwrap(), before);
            assert_eq!(m.read_u32(0x8000).unwrap(), 0x1234_5678);
        }
    }
}
