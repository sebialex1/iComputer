//! End-to-end libc++ condition-variable dispatch through real guest callbacks.
//! A one-slot request queue models the producer/worker synchronization only;
//! the "request" is an integer and has no network or other host side effects.

use wineglass_runtime::{CpuState, GuestMemory, Machine, ResolvedImport, StubRegistry};

const START: u64 = 0x1000;
const PRODUCE: u64 = 0x1080;
const TICK: u64 = 0x1100;
const WORKER: u64 = 0x1200;
const MUTEX: u16 = 0x1800;
const COND: u16 = 0x1840;
const THREAD_ID: u16 = 0x1880;
const REQUEST: u16 = 0x1888;
const HANDLED: u16 = 0x1890;
const EMPTY_CHECKS: u16 = 0x1898;
const STACK_TOP: u64 = 0x5000;
const CREATE: u64 = 0x3000;
const LOCK: u64 = 0x3010;
const UNLOCK: u64 = 0x3020;
const WAIT: u64 = 0x3030;
const NOTIFY: u64 = 0x3040;

const fn mov_x(register: u32, imm: u16) -> u32 {
    0xd280_0000 | ((imm as u32) << 5) | register
}

const fn branch(pc: u64, target: u64, link: bool) -> u32 {
    let displacement = (target as i64 - pc as i64) / 4;
    (if link { 0x9400_0000 } else { 0x1400_0000 }) | ((displacement as u32) & 0x03ff_ffff)
}

fn code(memory: &mut GuestMemory, address: u64, words: &[u32]) {
    for (i, &word) in words.iter().enumerate() {
        memory.write_u32(address + 4 * i as u64, word).unwrap();
    }
}

fn fixture() -> Machine {
    let mut memory = GuestMemory::new();
    memory.map_region(0x1000, 0x1000);
    memory.map_region(0x4000, 0x1000);
    memory.write_u64(MUTEX.into(), 0x32aa_aba7).unwrap(); // Darwin static mutex
    memory.write_u64(COND.into(), 0x3cb0_b1bb).unwrap(); // Darwin static condition
    code(
        &mut memory,
        START,
        &[
            mov_x(0, THREAD_ID),
            mov_x(1, 0),             // default pthread attributes
            mov_x(2, WORKER as u16), // entry
            mov_x(3, 0),             // argument
            branch(START + 16, CREATE, false),
        ],
    );
    code(
        &mut memory,
        PRODUCE,
        &[
            0xa9bf_7bf4, // stp x20, x30, [sp,#-16]!
            0xaa00_03f4, // mov x20, x0 (request payload)
            mov_x(0, MUTEX),
            branch(PRODUCE + 12, LOCK, true),
            mov_x(8, REQUEST),
            0xf900_0114, // str x20, [x8]; predicate updated under the lock
            mov_x(0, MUTEX),
            branch(PRODUCE + 28, UNLOCK, true),
            mov_x(0, COND),
            branch(PRODUCE + 36, NOTIFY, true), // app notifies after unlock
            0xa8c1_7bf4,                        // ldp x20, x30, [sp],#16
            0xd65f_03c0,                        // ret
        ],
    );
    code(
        &mut memory,
        TICK,
        &[
            mov_x(8, 4096), // independent display work yields several worker slices
            0xf100_0508,    // subs x8, x8, #1
            0x54ff_ffe1,    // b.ne to SUBS
            mov_x(0, 42),
            0xd65f_03c0, // ret
        ],
    );
    code(
        &mut memory,
        WORKER,
        &[
            0xa9be_7bf3, // stp x19, x30, [sp,#-32]!
            mov_x(19, MUTEX),
            0xaa13_03e0, // mov x0, x19
            branch(WORKER + 12, LOCK, true),
            0xf900_0bf3, // str x19, [sp,#16] (unique_lock mutex pointer)
            0x5280_0028, // mov w8, #1
            0x3900_63e8, // strb w8, [sp,#24] (unique_lock owns mutex)
            mov_x(8, REQUEST),
            0xf940_0109, // ldr x9, [x8]
            0xb500_0129, // cbnz x9, +36 to consume the request
            mov_x(10, EMPTY_CHECKS),
            0xb940_014b, // ldr w11, [x10]
            0x1100_056b, // add w11, w11, #1
            0xb900_014b, // str w11, [x10]
            mov_x(0, COND),
            0x9100_43e1, // add x1, sp, #16 (unique_lock address)
            branch(WORKER + 64, WAIT, true),
            branch(WORKER + 68, WORKER + 28, false), // always recheck predicate
            0xf900_011f, // str xzr, [x8] (clear request while holding the mutex)
            mov_x(8, HANDLED),
            0xf900_0109, // str x9, [x8] (record dispatch)
            0xaa13_03e0, // mov x0, x19
            branch(WORKER + 88, UNLOCK, true),
            mov_x(0, 0),
            0xa8c2_7bf3, // ldp x19, x30, [sp],#32
            0xd65f_03c0, // ret
        ],
    );
    let imports = [
        (CREATE, "_pthread_create"),
        (LOCK, "__ZNSt3__15mutex4lockEv"),
        (UNLOCK, "__ZNSt3__15mutex6unlockEv"),
        (
            WAIT,
            "__ZNSt3__118condition_variable4waitERNS_11unique_lockINS_5mutexEEE",
        ),
        (NOTIFY, "__ZNSt3__118condition_variable10notify_oneEv"),
    ]
    .into_iter()
    .map(|(stub_addr, name)| ResolvedImport {
        name: name.into(),
        library: None,
        stub_addr,
        known: true,
    })
    .collect();
    Machine::new(
        CpuState::new(START, STACK_TOP),
        memory,
        StubRegistry::with_builtins(),
        imports,
    )
}

fn launch(machine: &mut Machine) {
    assert_eq!(machine.call_guest_callback(START, &[], &[], 64), Ok(0));
    assert_ne!(machine.memory.read_u64(THREAD_ID.into()).unwrap(), 0);
}

fn tick(machine: &mut Machine) {
    assert_eq!(machine.call_guest_callback(TICK, &[], &[], 16_384), Ok(42));
}

fn submit_and_verify(machine: &mut Machine, payload: u64) {
    machine
        .call_guest_callback(PRODUCE, &[payload], &[], 64)
        .unwrap();
    tick(machine);
    assert_eq!(machine.memory.read_u64(HANDLED.into()).unwrap(), payload);
    assert_eq!(machine.memory.read_u64(REQUEST.into()).unwrap(), 0);
}

#[test]
fn queued_request_before_worker_wait_is_not_lost() {
    let mut machine = fixture();
    launch(&mut machine);
    submit_and_verify(&mut machine, 0x1234);
    assert_eq!(machine.memory.read_u32(EMPTY_CHECKS.into()).unwrap(), 0);
}

#[test]
fn parked_worker_dispatches_after_libcxx_notify_one() {
    let mut machine = fixture();
    launch(&mut machine);
    tick(&mut machine);
    assert_eq!(machine.memory.read_u32(EMPTY_CHECKS.into()).unwrap(), 1);
    assert_eq!(machine.memory.read_u64(HANDLED.into()).unwrap(), 0);
    submit_and_verify(&mut machine, 0x5678);
    assert_eq!(machine.memory.read_u32(EMPTY_CHECKS.into()).unwrap(), 1);
}
