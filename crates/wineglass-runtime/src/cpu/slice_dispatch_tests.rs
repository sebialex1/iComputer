use super::*;

fn make(words: &[u32], fast: bool) -> Machine {
    let mut m = GuestMemory::new();
    m.map_region(0x1000, 0x1000);
    m.map_region(0x3000, 0x1000);
    for (i, &v) in words.iter().enumerate() {
        m.write_u32(0x1000 + 4 * i as u64, v).unwrap();
    }
    let mut cpu = CpuState::new(0x1000, 0x3f00);
    cpu.x[0] = 0x3010;
    cpu.x[1] = 0x1234;
    cpu.x[2] = 0x54321;
    cpu.x[30] = EXIT_SENTINEL;
    let mut machine = Machine::new(cpu, m, StubRegistry::new(), vec![]);
    machine.fast_instruction_slice = fast;
    machine
}
fn check(words: &[u32], budget: u64, setup: impl Fn(&mut Machine)) {
    let (mut a, mut b) = (make(words, false), make(words, true));
    setup(&mut a);
    setup(&mut b);
    let ra = a.run_to_exit(budget);
    let rb = b.run_to_exit(budget);
    assert_eq!(ra, rb);
    assert_eq!(a.steps, b.steps);
    assert_eq!(a.next_thread_slice, b.next_thread_slice);
    assert_eq!(format!("{:?}", a.cpu), format!("{:?}", b.cpu));
    for page in [0x1000, 0x3000] {
        assert_eq!(
            a.memory.read_bytes(page, 4096).unwrap(),
            b.memory.read_bytes(page, 4096).unwrap()
        );
    }
}
#[test]
fn slice_preserves_architecture_boundaries_and_errors() {
    // Loop over load / add / store / arithmetic / back-branch, with exact budget cutoffs.
    let loopcode = [0xf9400003, 0x91000463, 0xf9000003, 0x9b027c24, 0x17fffffc];
    for n in [
        0, 1, 2, 3, 4, 5, 7, 31, 32, 63, 64, 65, 191, 1024, 2047, 2048, 2049, 2891,
    ] {
        check(&loopcode, n, |_| {});
    }
    for words in [
        &[0xd65f03c0][..],
        &[0xd61f0020],
        &[0xd63f0040],
        &[0x00000000],
        &[0xf9400003],
    ] {
        for v in [0, EXIT_SENTINEL, EXIT_SENTINEL - 16, 0x2001, u64::MAX] {
            check(words, 256, |m| {
                m.cpu.x[0] = v;
                m.cpu.x[1] = v;
                m.cpu.x[2] = v;
            });
        }
    }
    // A code store changes the next fetched word even inside one slice.
    check(&[0xb9000001, 0x91000442, 0xd65f03c0], 12, |m| {
        m.cpu.x[0] = 0x1004;
        m.cpu.x[1] = 0x91000842;
    });
}
#[test]
fn slice_stays_out_of_observed_and_stub_execution() {
    let mut m = make(&[0x14000000], true);
    assert_eq!(m.try_unobserved_slice(63).unwrap(), 63);
    m.set_instruction_observer(Some(|_, _| {}));
    assert_eq!(m.try_unobserved_slice(63).unwrap(), 0);
    m.set_instruction_observer(None);
    m.trace = true;
    assert_eq!(m.try_unobserved_slice(63).unwrap(), 0);
    m.trace = false;
    m.stub_range = 0x1000..=0x2000;
    assert_eq!(m.try_unobserved_slice(63).unwrap(), 0);
    m.cpu.pc = EXIT_SENTINEL;
    assert_eq!(m.try_unobserved_slice(63).unwrap(), 0);
}
